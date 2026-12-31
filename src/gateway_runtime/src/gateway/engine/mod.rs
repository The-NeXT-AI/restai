//! One native HTTP execution pipeline, used by CLI and embedded gateways.
//! Pure conversion/usage comes from restai-kernel; I/O and scheduling stay here.

mod admission;
mod catalog;
mod channel;
mod chat_integrity;
mod counting;
mod federation;
mod gemini_history;
mod http_policy;
mod inference_retry;
mod live_webrtc;
mod sealed_chat;
mod upstream_error;
use admission::RequestTicket;
pub(crate) mod body;
mod limits;
mod media;
mod operations;
mod response_compat;
mod server_tools;
mod speech_bridge;
mod speech_websocket;
mod stop_sequences;
mod transport;
mod upstream;
mod video;
mod websocket;
pub use limits::Resources;
use limits::{BodyLease, Scope, ScopePermit};

use body::{WireBody, event_batches, frames, full, json_body};

use crate::{
    Error, Result,
    buffer::{BufferLease, BufferPool, PooledBytes},
    config::{Config, Route, request_fields},
    plugin::{self, Filter, Registry, RequestContext},
    protocol::{ProtocolAdapter, StreamDecoder, StreamEncoder},
    sse,
    state::Phase,
};
use bytes::Bytes;
use futures_util::StreamExt;
use http::{Request, Response, StatusCode, header};
use http_body::{Body as HttpBody, Frame};
use http_body_util::{BodyExt, combinators::UnsyncBoxBody};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout},
};

// The default preserves the existing SDK body type; only the private wire path
// uses scatter/gather data so one buffer chain becomes one HTTP chunk.
pub type Body<D = Bytes> = UnsyncBoxBody<D, Error>;
static REQUEST_ID: AtomicU64 = AtomicU64::new(1);
#[derive(Clone)]
struct PreparedRoute {
    billing: Option<Arc<crate::telemetry::PreparedBilling>>,
    byok: bool,
    /// Any reachable channel of this entry path takes a caller key; the header
    /// is interpreted at admission even before the channel is selected.
    byok_exposed: bool,
    s3_audio: bool,
    s3_video: bool,
    access_route_id: Option<usize>,
    config: Route,
    label: Arc<str>,
    effective_model: Option<Arc<str>>,
    metering_model: Option<Arc<str>>,
    portal_channel: Option<Arc<crate::portal::control::Channel>>,
    client: Arc<dyn ProtocolAdapter>,
    upstream: Arc<dyn ProtocolAdapter>,
    http_policy: Option<Arc<dyn plugin::HttpPolicy>>,
    headers: http::HeaderMap,
    model_json: Option<Bytes>,
    request_fields: Option<Arc<request_fields::Prepared>>,
    operation_price: Option<Arc<crate::billing::Pricing>>,
    urls: [reqwest::Url; 2],
    pools: [Option<Arc<transport::OriginPool>>; 2],
    peer_provider: Option<Arc<federation::Import>>,
    path_metadata: Option<crate::protocol::RequestMetadata>,
    admission: Arc<Scope>,
    reading_admission: Arc<Scope>,
    upstream_admission: Arc<Scope>,
}

struct InferenceTarget<'a> {
    client_headers: Option<&'a http::HeaderMap>,
    peer_permit: Option<Box<federation::Permit>>,
    deployment: Option<&'a mut crate::routing::Lease>,
    route: &'a PreparedRoute,
    credential: Option<&'a crate::config::Credential>,
    http: http_policy::RequestChanges,
    header_timeout: Duration,
}
struct CandidateAdmission {
    origin: ScopePermit,
    peer: Option<Box<federation::Permit>>,
}

impl PreparedRoute {
    fn admit_candidate(
        &self,
        catalogs: Option<&federation::Catalogs<'_>>,
        model: &str,
        limit: usize,
    ) -> Result<Option<CandidateAdmission>> {
        let origin = match self.upstream_admission.acquire(limit) {
            Ok(permit) => permit,
            Err(Error::Busy) => return Ok(None),
            Err(e) => return Err(e),
        };
        let peer = if let Some(provider) = &self.peer_provider {
            let Some(permit) = catalogs
                .expect("peer group snapshots")
                .reserve(provider, self.authorization_model(model))?
            else {
                return Ok(None);
            };
            Some(permit)
        } else {
            None
        };
        Ok(Some(CandidateAdmission { origin, peer }))
    }

    fn compatible_conversion(&self, strict: bool) -> bool {
        !strict
            && self.client.builtin_protocol().is_some()
            && self.upstream.builtin_protocol().is_some()
            && Conversion::supports(self.client.name(), self.upstream.name())
            && self
                .http_policy
                .as_ref()
                .is_none_or(|p| p.compatible_conversion())
    }

    fn authorization_model<'a>(&'a self, requested: &'a str) -> &'a str {
        self.metering_model
            .as_deref()
            .or(self.effective_model.as_deref())
            .unwrap_or(requested)
    }
    fn request_headers(
        &self,
        credential: Option<&crate::config::Credential>,
    ) -> Result<std::borrow::Cow<'_, http::HeaderMap>> {
        self.dispatch_headers(credential)
            .map(|(headers, _)| headers)
    }
    fn dispatch_headers(
        &self,
        credential: Option<&crate::config::Credential>,
    ) -> Result<(std::borrow::Cow<'_, http::HeaderMap>, Option<usize>)> {
        if let Some(channel) = &self.portal_channel {
            if !channel.available() {
                return Err(Error::Policy {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    reason: "channel_unavailable",
                    retry_after: None,
                });
            }
            if let Some(keys) = &channel.key_pool {
                if self.byok || credential.is_some() {
                    return Err(Error::Config("pooled route cannot use BYOK".into()));
                }
                let (index, key) = keys.pick().ok_or(Error::Policy {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    reason: "channel_pool_exhausted",
                    retry_after: None,
                })?;
                let mut headers = self.upstream.upstream_headers(Some(key))?;
                if let Some(nested) = self.headers.get("x-restai-upstream-key") {
                    headers.insert("x-restai-upstream-key", nested.clone());
                }
                return Ok((std::borrow::Cow::Owned(headers), Some(index)));
            }
        }
        let headers = match (self.byok, credential) {
            (true, Some(credential)) => {
                credential.authorize(&self.urls[0])?;
                Ok(std::borrow::Cow::Owned(
                    self.upstream.upstream_headers(Some(credential.key()))?,
                ))
            }
            (false, None) => Ok(std::borrow::Cow::Borrowed(&self.headers)),
            _ => Err(Error::Policy {
                status: StatusCode::UNAUTHORIZED,
                reason: "invalid_byok_key",
                retry_after: None,
            }),
        }?;
        Ok((headers, None))
    }
    fn observe_credential(
        &self,
        index: Option<usize>,
        status: StatusCode,
        headers: &http::HeaderMap,
    ) {
        if let (Some(index), Some(keys)) = (
            index,
            self.portal_channel
                .as_ref()
                .and_then(|c| c.key_pool.as_ref()),
        ) {
            keys.observe(index, status, headers.get(header::RETRY_AFTER));
        }
    }
}
use crate::protocol::compatibility::Conversion;
type ForwardedFields = Option<serde_json::Map<String, Value>>;

fn decode_conversion_request(
    client: &dyn ProtocolAdapter,
    input: &mut [u8],
    path: &str,
    model_in_path: bool,
    policy: Option<&request_fields::Prepared>,
    target: Option<&str>,
) -> Result<(
    crate::protocol::RequestMetadata,
    crate::protocol::GenerateRequest,
    ForwardedFields,
    Conversion,
)> {
    if policy.is_none() && target.is_none() {
        let (metadata, canonical) = client.decode_request_buffer(input, path)?;
        return Ok((metadata, canonical, None, Conversion::default()));
    };
    let mut input: Value = crate::json::from_mut_slice(input)?;
    let forwarded = policy.map(|p| p.extract(&mut input)).transpose()?;
    let metadata = client.request_metadata(&input, path)?;
    if model_in_path {
        input["model"] = json!(metadata.model);
        input["stream"] = json!(metadata.stream);
    }
    let conversion = Conversion::prepare(client.name(), target, &mut input)?;
    let canonical = client.decode_request(input)?;
    Ok((metadata, canonical, forwarded, conversion))
}

fn finish_conversion(
    conversion: Conversion,
    output: Value,
    forwarded: ForwardedFields,
    shared: bool,
) -> Result<Value> {
    if shared && conversion.uses_hosted_tools() {
        return Err(Error::Unsupported(
            "hosted tools require an authorized native endpoint".into(),
        ));
    }
    if !conversion.adjustments().is_empty() {
        tracing::debug!(fields = ?conversion.adjustments(), "omitted or approximated cross-protocol options");
    }
    merge_forwarded(conversion.finish(output)?, forwarded)
}

fn merge_forwarded(mut output: Value, fields: ForwardedFields) -> Result<Value> {
    if let Some(fields) = fields
        && !fields.is_empty()
    {
        let object = output.as_object_mut().ok_or_else(|| {
            Error::Protocol("cannot forward fields to a non-object upstream request".into())
        })?;
        for (key, value) in fields {
            if object.contains_key(&key) {
                return Err(Error::Invalid(format!(
                    "forwarded request field conflicts with converted upstream field: {key}"
                )));
            }
            object.insert(key, value);
        }
    }
    Ok(output)
}

// Keep correlation LAST, including duplicate-value order, and retain reqwest's
// header validation/error mapping. The ordinary no-correlation path only moves
// the request; it never constructs another builder or clones the client.
fn append_correlation(
    client: &reqwest::Client,
    request: reqwest::Request,
    correlation: Option<String>,
) -> Result<reqwest::Request> {
    match correlation {
        Some(id) => reqwest::RequestBuilder::from_parts(client.clone(), request)
            .header("x-client-request-id", id)
            .build()
            .map_err(Error::http),
        None => Ok(request),
    }
}
#[inline]
fn observe_response(
    response: Response<WireBody>,
    observation: &mut Option<crate::telemetry::Observation>,
) -> Response<WireBody> {
    #[cfg(feature = "otel")]
    {
        crate::telemetry::otel::hold_report(response, observation)
    }
    #[cfg(not(feature = "otel"))]
    {
        let _ = observation;
        response
    }
}
pub struct PreparedGateway {
    #[cfg(feature = "otel")]
    otel: Option<Arc<crate::telemetry::otel::Runtime>>,
    logs: Arc<crate::logging::Logs>,
    model_catalog: Vec<catalog::CatalogModel>,
    federation: Option<federation::Prepared>,
    reverse_edge_owner: Option<std::sync::Weak<Self>>,
    tokenizers: crate::token_counting::Prepared,
    models_label: Arc<str>,
    models_metrics: Option<Arc<crate::telemetry::Series>>,
    count_metrics: std::collections::HashMap<&'static str, Arc<crate::telemetry::Series>>,
    byok: Option<crate::config::PreparedByok>,
    server_tools: Option<Arc<crate::server_tools::Prepared>>,
    access_lane: usize,
    config: Config,
    registry: Registry,
    routes: Vec<PreparedRoute>,
    gemini_replay: bool,
    routing: crate::routing::PreparedRouting,
    metric_series: Vec<Option<Arc<crate::telemetry::Series>>>,
    unmatched_metrics: Option<Arc<crate::telemetry::Series>>,
    unmatched_label: Arc<str>,
    metrics_key: Option<String>,
    reporter: Option<Arc<crate::telemetry::FileReporter>>,
    route_index: Option<std::collections::HashMap<String, usize>>,
    http: Arc<transport::ClientPool>,
    pool: Arc<BufferPool>,
    pub(crate) resources: Arc<Resources>,
    route_limit: usize,
    reading_limit: usize,
    upstream_limit: usize,
    gateway_key: Option<String>,
    live_webrtc: Option<Box<live_webrtc::Prepared>>,
    media_store: Option<Arc<crate::storage::Store>>,
    media_admission: Option<Arc<Scope>>,
    access: Option<Arc<crate::access::PreparedAccess>>,
    portal: Option<Arc<crate::portal::Portal>>,
}
struct Lifecycle {
    log_state: Option<Arc<crate::logging::RequestLogState>>,
    byok: Option<crate::config::Credential>,
    // The selected channel bills the caller's key; `byok` alone only says the
    // caller offered one, which static channels must never consume.
    byok_active: bool,
    // Provider completion and downstream delivery are independent. Once the
    // complete source response has been validated, output-hook/encoding errors
    // cannot revoke its trusted final usage. Stream parser errors still can.
    upstream_complete: bool,
    server_tool_run: bool,
    manual_channel: Option<String>,
    routing_identity: Option<(u64, u64)>,
    credentials: Option<crate::routing::CredentialOrder>,
    credential_attempts: Option<crate::routing::CredentialAttempts>,
    server_tool_resources: Option<Box<server_tools::RunResources>>,
    access: Option<RequestTicket>,
    observation: Option<crate::telemetry::Observation>,
    schedule: Option<crate::routing::Schedule>,
    deployment: Option<crate::routing::Lease>,
    ctx: RequestContext,
    filters: Vec<Box<dyn Filter>>,
    _permit: Option<OwnedSemaphorePermit>,
    _scopes: smallvec::SmallVec<[ScopePermit; 2]>,
    _body_budget: BodyLease,
    observer: Option<Arc<dyn crate::Observer>>,
}
impl Drop for Lifecycle {
    fn drop(&mut self) {
        if let Some(run) = &mut self.schedule {
            run.finish(self.ctx.state.phase(), self.upstream_complete);
        }
        plugin::finalize(&mut self.ctx);
        if self.ctx.state.phase() == Phase::Failed
            && let Some(state) = &self.log_state
        {
            state.fail();
        }
        if self.ctx.state.phase() == Phase::Failed && !self.upstream_complete {
            if let Some(a) = &mut self.access {
                a.invalidate_usage();
            }
            if let Some(d) = &mut self.deployment {
                d.invalidate_usage();
            }
            if let Some(o) = &mut self.observation
                && !self.server_tool_run
            {
                o.report.usage_complete = false;
                o.reset_preview();
            }
        }
        if let Some(deployment) = &mut self.deployment {
            // Output hooks/encoding are gateway failures, not a reason to open
            // the circuit for a provider that completed successfully.
            deployment.finish(if self.upstream_complete {
                Phase::Completed
            } else {
                self.ctx.state.phase()
            });
        }
        if let Some(observation) = &mut self.observation {
            #[cfg(feature = "otel")]
            observation.end_upstream(
                self.upstream_complete,
                self.ctx.state.phase() == Phase::Failed,
            );
            observation.finish(self.ctx.state.phase());
            if self.ctx.state.phase() == Phase::Failed && observation.report.error.is_none() {
                observation.report.error = Some("upstream_or_stream_failure");
            }
            if let Some(access) = &self.access
                && access.metered()
            {
                observation.usage(access.usage(), access.usage_complete());
            }
        }
        for filter in self.filters.iter_mut().rev() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                filter.on_finish(&self.ctx)
            }))
            .is_err()
            {
                tracing::warn!("gateway finish hook panicked");
            }
        }
        if let Some(observer) = &self.observer {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_finish(&self.ctx)
            }));
        }
        tracing::info!(request_id=self.ctx.id,route=%self.ctx.route,phase=?self.ctx.state.phase(),elapsed_ms=self.ctx.started.elapsed().as_millis(),"request finalized");
    }
}
// Transformed responses no longer borrow the upstream slab. Return it before
// handing output to a potentially slow client; raw responses retain ownership.
fn response_bytes(lease: BufferLease, transformed: Option<Bytes>) -> (Bytes, Option<PooledBytes>) {
    if let Some(output) = transformed {
        drop(lease);
        (output, None)
    } else {
        let owner = lease.freeze();
        (owner.bytes().clone(), Some(owner))
    }
}
pub(crate) fn error_response(
    error: &Error,
    protocol: Option<&dyn ProtocolAdapter>,
) -> Response<WireBody> {
    let message = match error {
        Error::Policy { reason, .. } => (*reason).into(),
        Error::Invalid(m) | Error::Unsupported(m) | Error::Upstream { message: m, .. } => m.clone(),
        Error::Limit(m) => format!("limit exceeded: {m}"),
        Error::Timeout(m) => format!("timeout: {m}"),
        Error::Busy => "gateway at capacity".into(),
        Error::Json(_) | Error::CompatJson(_) => "invalid JSON request".into(),
        Error::Protocol(_) => speech_bridge::public_error(error)
            .unwrap_or("upstream or gateway failure")
            .into(),
        _ => "upstream or gateway failure".into(),
    };
    let body = protocol.map_or_else(
        || json!({"error":{"type":"gateway_error","message":message}}),
        |adapter| adapter.error_body(error.status(), &message),
    );
    let mut builder = Response::builder().status(error.status());
    if let Error::Upstream {
        retry_after: Some(value),
        ..
    } = error
    {
        builder = builder.header(header::RETRY_AFTER, value.clone());
    }
    if let Error::Policy { retry_after, .. } = error {
        if let Some(seconds) = retry_after {
            builder = builder.header(header::RETRY_AFTER, seconds.to_string());
        }
        if error.status() == StatusCode::UNAUTHORIZED {
            builder = builder.header(header::WWW_AUTHENTICATE, "Bearer");
        }
    }
    builder
        .header(header::CONTENT_TYPE, "application/json")
        .body(full(Bytes::from(
            crate::json::to_vec(&body).expect("serializable error"),
        )))
        .expect("static response")
}
impl Lifecycle {
    async fn finish_accounting(&mut self) -> Result<()> {
        if let Some(t) = &mut self.access {
            t.finish().await?;
        }
        Ok(())
    }
    fn durable(&self) -> bool {
        self.access.as_ref().is_some_and(|t| t.durable())
    }

    fn strict_metering(&self) -> bool {
        self.access.as_ref().is_some_and(|a| a.metered())
            || self
                .deployment
                .as_ref()
                .is_some_and(|d| d.requires_metering())
    }
    fn wants_usage(&self) -> bool {
        self.strict_metering() || self.observation.as_ref().is_some_and(|o| o.usage_enabled)
    }
    fn observe_usage(
        &mut self,
        record: &crate::billing::BillingRecord,
        complete: bool,
    ) -> Result<()> {
        if let Some(a) = &mut self.access {
            a.observe(record, complete)?;
        }
        if let Some(d) = &mut self.deployment {
            d.observe(record, complete)?;
        }
        if let Some(o) = &mut self.observation {
            o.usage(record, complete);
            if complete && o.report.billing_preview.is_some() {
                o.preview(crate::billing::rating::UsageFacts::Tokens(record));
            }
        }
        Ok(())
    }
}
impl PreparedGateway {
    /// Pin accepted routing policies/debt immediately before publishing a snapshot.
    /// Native composition hosts must call this only after ALL workers prepare;
    /// an abandoned candidate must never commit its new IDs to shared state.
    pub fn commit_prepared_state(&self) {
        #[cfg(feature = "otel")]
        if let Some(runtime) = &self.otel {
            self.resources.otel.commit(runtime);
        }
        self.resources.routing.commit(&self.routing);
        self.resources.federation.commit(self);
        self.start_federation();
    }
    #[doc(hidden)]
    pub fn start_federation(&self) {
        if let Some(federation) = &self.federation {
            federation.start(self);
        }
    }
    pub fn logs(&self) -> Arc<crate::logging::Logs> {
        self.logs.clone()
    }
    pub fn begin_request<B>(&self, req: &Request<B>) -> Option<crate::logging::RequestLog> {
        self.logs
            .begin_request(req, REQUEST_ID.fetch_add(1, Ordering::Relaxed))
    }
    pub async fn flush_telemetry(&self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        let log_grace = if self.config.observability.otel.enabled {
            grace.min(Duration::from_millis(100))
        } else {
            grace
        };
        let logs_flushed = self.logs.flush(log_grace).await;
        let mut flushed = logs_flushed;
        #[cfg(feature = "otel")]
        if let Some(runtime) = &self.otel {
            flushed &= runtime
                .shutdown(deadline.saturating_duration_since(Instant::now()))
                .await;
        }
        if let Some(sink) = &self.reporter {
            sink.close();
            while sink.pending() != 0 && sink.healthy() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            flushed &= sink.pending() == 0 && sink.healthy();
        }
        flushed
    }

    pub fn telemetry_shutdown_timeout(&self) -> Duration {
        Duration::from_millis(
            100 + if self.config.observability.otel.enabled {
                self.config.observability.otel.shutdown_timeout_ms
            } else {
                0
            },
        )
    }
    pub fn binding_cache_status(
        &self,
    ) -> Result<Option<crate::routing::binding_cache::BindingCacheStatus>> {
        self.routing.binding_status()
    }
    pub fn deployment_status(&self) -> Vec<crate::routing::DeploymentStatus> {
        self.routing.status()
    }
    pub fn metrics(&self) -> String {
        let mut text = self.resources.telemetry.render();
        #[cfg(feature = "otel")]
        text.push_str(&self.resources.otel.render());
        {
            use std::fmt::Write;
            for (index, status) in self.logs.status().iter().enumerate() {
                let _ = writeln!(
                    text,
                    "restai_log_sink_healthy{{sink=\"{index}\"}} {}\nrestai_log_sink_dropped_total{{sink=\"{index}\"}} {}\nrestai_log_sink_write_errors_total{{sink=\"{index}\"}} {}",
                    u8::from(status.healthy),
                    status.dropped,
                    status.write_errors
                );
            }
        }
        if let Some(tools) = &self.server_tools {
            text.push_str(&tools.shared.metrics());
        }
        use std::fmt::Write;
        self.routing.write_routing_metrics(&mut text);
        for (id, inflight) in self.routing.quota_status() {
            let _ = writeln!(
                text,
                "restai_upstream_quota_inflight{{quota=\"{id}\"}} {inflight}"
            );
        }
        for d in self.deployment_status() {
            let id = d.id.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(
                text,
                "restai_deployment_inflight{{deployment=\"{id}\"}} {}\nrestai_deployment_failures_total{{deployment=\"{id}\"}} {}\nrestai_deployment_dispatches_total{{deployment=\"{id}\"}} {}\nrestai_deployment_rejections_total{{deployment=\"{id}\"}} {}",
                d.inflight, d.failures, d.dispatched, d.rejected
            );
        }
        let _ = writeln!(
            text,
            "restai_buffered_body_bytes {}\nrestai_inflight_requests {}\nrestai_reading_requests {}\nrestai_upstream_drains {}\nrestai_ready {}",
            self.resources.bodies.used(),
            self.config.max_inflight - self.resources.inflight.available_permits(),
            self.config.max_reading - self.resources.reading.available_permits(),
            self.resources.tasks.status().upstream_drains,
            u8::from(self.ready())
        );
        if let Some(sink) = &self.reporter {
            let _ = writeln!(
                text,
                "restai_telemetry_exporter_healthy {}\nrestai_telemetry_exporter_pending {}\nrestai_telemetry_exporter_dropped_total {}",
                u8::from(sink.healthy()),
                sink.pending(),
                sink.dropped()
            );
        }
        if let Some(portal) = &self.portal {
            let s = portal.control_status();
            let _ = writeln!(
                text,
                "restai_control_desired_revision {}\nrestai_control_applied_revision {}\nrestai_control_last_sync_ms {}\nrestai_control_rejected {}",
                s.desired_revision,
                s.applied_revision,
                s.last_sync_ms,
                u8::from(s.state == "rejected")
            );
        }
        if let Some(a) = self.accounting_status() {
            let _ = writeln!(
                text,
                "restai_accounting_pending {}\nrestai_accounting_healthy {}\nrestai_accounting_unknown_total {}\nrestai_accounting_settled_total {}",
                a.pending,
                u8::from(a.healthy),
                a.unknown,
                a.settled
            );
            let _ = writeln!(
                text,
                "restai_video_tasks {}\nrestai_video_unsettled {}\nrestai_video_settled {}",
                a.video_tasks, a.video_unsettled, a.video_settled
            );
        }
        text
    }
    pub fn ready(&self) -> bool {
        self.portal.as_ref().is_none_or(|p| p.control_ready())
            && self
                .accounting_status()
                .is_none_or(|s| s.healthy && !s.closed)
            && (!self.config.observability.readiness_requires_deployments || self.routing.ready())
    }
    pub fn metrics_authorized(&self, headers: &http::HeaderMap) -> bool {
        let mut h = headers.get_all(header::AUTHORIZATION).iter();
        let supplied = h
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        h.next().is_none()
            && self
                .metrics_key
                .as_ref()
                .zip(supplied)
                .is_some_and(|(key, v)| constant_time_eq(key.as_bytes(), v.as_bytes()))
    }

    pub fn accounting_status(&self) -> Option<crate::access::AccountingStatus> {
        self.portal
            .as_ref()
            .map(|p| p.status())
            .or_else(|| self.access.as_ref().and_then(|a| a.accounting_status()))
    }

    pub(crate) fn server_tools_config(
        &self,
    ) -> Option<Arc<crate::server_tools::ServerToolsConfig>> {
        self.registry.server_tools().cloned()
    }
    pub(crate) fn has_protocol(&self, name: &str) -> bool {
        self.registry.adapter(name).is_ok()
    }

    pub(crate) fn prepare(
        mut config: Config,
        registry: Registry,
        resources: Arc<Resources>,
        previous: Option<&Self>,
        secrets: &crate::config::secrets::ResolvedSecrets,
    ) -> Result<Arc<Self>> {
        if previous.is_some_and(|old| old.config.observability.otel != config.observability.otel) {
            return Err(Error::Config(
                "OTel configuration changes require a new instance".into(),
            ));
        }
        let federation_synthetic_entry = federation::Prepared::add_import_entry(&mut config);
        config.validate(&registry)?;
        let tokenizers = crate::token_counting::Prepared::prepare(
            &config.token_counting,
            &resources.tokenizers,
        )?;
        let server_tools = registry
            .server_tools()
            .map(|tools| {
                crate::server_tools::Prepared::prepare(
                    tools.clone(),
                    &config,
                    secrets,
                    &resources.server_tools,
                )
            })
            .transpose()?;
        let media_store = config
            .media_storage
            .as_ref()
            .map(|c| {
                crate::storage::Store::prepare(
                    c,
                    secrets,
                    previous
                        .filter(|p| {
                            p.config.connect_timeout_secs == config.connect_timeout_secs
                                && p.config.upstream_ca_file == config.upstream_ca_file
                        })
                        .and_then(|p| p.media_store.as_ref()),
                    &config,
                )
            })
            .transpose()?;
        let media_admission = config
            .media_storage
            .as_ref()
            .map(|_| resources.upstream("s3:media-storage"));
        let http = transport::ClientPool::prepare(&config, previous.map(|old| &old.http))?;
        let gateway_key = config
            .gateway_api_key_env
            .as_deref()
            .map(|name| secrets.get(name))
            .transpose()?;
        let sources = federation::Sources::prepare(
            &config,
            &resources,
            secrets,
            &http,
            gateway_key.as_deref(),
        )?;
        let (routing, expanded) = crate::routing::PreparedRouting::prepare_resolved(
            &config,
            &registry,
            &resources.routing,
            Some(secrets),
        )?;
        let prices = config.observability.prepare_billing(&registry)?;
        let operation_prices: std::collections::HashMap<_, _> = config
            .observability
            .operation_prices
            .iter()
            .map(|p| {
                let origin =
                    crate::config::price_origin(&p.origin).expect("validated price origin");
                (
                    (p.protocol.as_str(), p.model.as_str(), origin),
                    Arc::new(p.pricing.clone()),
                )
            })
            .collect();
        // BYOK exposure is a path property. Index it once before expanding
        // routes to avoid scanning every group and deployment for each route.
        let byok_ids: std::collections::HashSet<_> = config
            .routing
            .deployments
            .iter()
            .filter(|d| d.byok)
            .map(|d| d.id.as_str())
            .collect();
        let byok_paths: std::collections::HashSet<_> = config
            .routing
            .models
            .iter()
            .filter(|m| {
                m.deployments
                    .iter()
                    .any(|id| byok_ids.contains(id.as_str()))
            })
            .map(|m| m.path.as_str())
            .collect();
        let base_count = config.routes.len();
        let all_routes: Vec<_> = config.routes.iter().chain(expanded.iter()).collect();
        let mut routes = all_routes
            .iter()
            .copied()
            .enumerate()
            .map(|(route_index, r)| {
                let upstream = registry.adapter(&r.upstream_protocol)?;
                let key = r
                    .api_key_env
                    .as_deref()
                    .map(|name| secrets.get(name))
                    .transpose()?;
                let peer_provider = sources.resolve(&r.upstream_url)?;
                let url = peer_provider.as_ref().map_or_else(
                    || reqwest::Url::parse(&r.upstream_url).expect("validated URL"),
                    |peer| {
                        let mut url = peer.inference_url();
                        if r.upstream_protocol == "openai-responses-ws" {
                            url.set_path(crate::config::federation::RESPONSES);
                        }
                        url
                    },
                );
                let origin = url.origin().ascii_serialization();
                let reverse = peer_provider.as_ref().is_some_and(|peer| peer.is_reverse());
                let urls = if r.portal_models
                    && crate::config::catalog_protocols::is_pending(&r.upstream_url)
                {
                    // A sentinel is never dialed. In particular, native Google
                    // adapters require real resource paths which do not exist
                    // until the first compatible catalog generation arrives.
                    [url.clone(), url]
                } else {
                    upstream.upstream_urls(url, r.upstream_model.as_deref())?
                };
                let mut headers = upstream.upstream_headers(key.as_deref())?;
                if let Some(peer) = &peer_provider {
                    peer.authorize(&mut headers);
                } else if let Some(name) = config.upstream_key_env.get(&format!(
                    "{}#{}",
                    r.upstream_url,
                    r.upstream_model.as_deref().unwrap_or("")
                )) {
                    if r.byok
                        || r.api_key_env.is_none()
                        || urls[0].scheme() != "https"
                        || r.upstream_protocol != "openai"
                    {
                        return Err(Error::Config(
                            "nested upstream key requires static HTTPS OpenAI credentials".into(),
                        ));
                    }
                    let value = secrets.get(name)?;
                    let mut value = http::HeaderValue::from_str(&value)
                        .map_err(|_| Error::Config("invalid nested upstream credential".into()))?;
                    value.set_sensitive(true);
                    headers.insert("x-restai-upstream-key", value);
                }
                let operation_price = if r.byok || operation_prices.is_empty() {
                    None
                } else {
                    r.upstream_model.as_deref().and_then(|model| {
                        operation_prices
                            .get(&(
                                upstream.name(),
                                model,
                                urls[0].origin().ascii_serialization(),
                            ))
                            .cloned()
                    })
                };
                let effective_model: Option<Arc<str>> =
                    r.upstream_model.as_deref().map(Arc::from).or_else(|| {
                        upstream
                            .path_metadata(urls[0].path())
                            .ok()
                            .flatten()
                            .map(|m| Arc::from(m.model))
                    });
                let billing = effective_model
                    .as_deref()
                    .filter(|_| !prices.is_empty())
                    .and_then(|model| {
                        prices
                            .get(&(
                                upstream.name(),
                                model,
                                urls[0].origin().ascii_serialization(),
                            ))
                            .and_then(|p| {
                                p.for_model(routing.metering_model(route_index).unwrap_or(model))
                            })
                    });
                Ok(PreparedRoute {
                    billing,
                    operation_price,
                    peer_provider,
                    byok: r.byok,
                    byok_exposed: r.byok || byok_paths.contains(r.path.as_str()),
                    s3_audio: config
                        .media_storage
                        .as_ref()
                        .is_some_and(|s| s.audio_routes.contains(&r.path)),
                    s3_video: config
                        .media_storage
                        .as_ref()
                        .is_some_and(|s| s.video_routes.contains(&r.path)),
                    access_route_id: None,
                    config: {
                        let mut route = r.clone();
                        if route.upstream_url.starts_with("peer:") {
                            route.upstream_url = urls[0].as_str().to_owned();
                        }
                        route
                    },
                    label: r.path.as_str().into(),
                    metering_model: routing.metering_model(route_index).map(Arc::from),
                    portal_channel: routing
                        .deployment_id(route_index)
                        .and_then(|id| config.portal_channels.get(id))
                        .cloned(),
                    effective_model,
                    pools: if reverse {
                        [None, None]
                    } else {
                        [http.origin(&urls[0]), http.origin(&urls[1])]
                    },
                    urls,
                    admission: resources.route(&r.path),
                    reading_admission: resources.reader(&r.path),
                    upstream_admission: resources.upstream(&origin),
                    path_metadata: registry
                        .adapter(&r.client_protocol)?
                        .path_metadata(&r.path)?,
                    client: registry.adapter(&r.client_protocol)?,
                    http_policy: registry.http_policy(&r.path),
                    request_fields: config
                        .request_fields
                        .get(&r.path)
                        .map(request_fields::RequestFieldPolicy::prepare)
                        .transpose()?
                        .flatten()
                        .map(Arc::new),
                    upstream,
                    headers,
                    model_json: r
                        .upstream_model
                        .as_ref()
                        .map(crate::json::to_vec)
                        .transpose()?
                        .map(Bytes::from),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let live_webrtc = config
            .live_webrtc
            .as_ref()
            .map(|policy| {
                live_webrtc::Prepared::new(policy, secrets, &http, &resources).map(Box::new)
            })
            .transpose()?;
        // Live sessions bypass HTTP body admission. Adding a Live route must
        // also leave the default execution limits for existing routes intact.
        let existing_routes = config
            .routes
            .iter()
            .filter(|r| r.client_protocol != "openai-live")
            .count();
        let limit_route_count = if existing_routes == 0 {
            base_count
        } else {
            existing_routes
        };
        let reading_limit = config.max_reading.div_ceil(limit_route_count.max(1));
        // Execution capacity is shared unless the operator opts into isolation.
        // The global semaphore still bounds the sum of all route/origin traffic.
        let route_limit = config.max_route_inflight.unwrap_or(config.max_inflight);
        let upstream_limit = config.max_upstream_inflight.unwrap_or(config.max_inflight);
        let access_lane = previous
            .map(|p| p.access_lane)
            .unwrap_or_else(|| resources.next_access_lane.fetch_add(1, Ordering::Relaxed));
        let portal = config
            .portal
            .as_ref()
            .map(|p| {
                crate::portal::Portal::prepare(
                    p,
                    secrets.get(&p.service_token_env)?,
                    &resources.portal,
                )
            })
            .transpose()?;
        if config.portal.is_none()
            && resources
                .portal
                .lock()
                .map_err(|_| Error::Config("portal state poisoned".into()))?
                .is_some()
        {
            return Err(Error::Config("disabling portal requires restart".into()));
        }
        let access = config
            .access
            .as_ref()
            .map(|a| {
                crate::access::PreparedAccess::prepare(
                    a,
                    config.billing_backend.as_ref(),
                    secrets,
                    &resources.access,
                    access_lane,
                    &config.routes,
                )
            })
            .transpose()?;
        if config.access.is_none()
            && resources
                .access
                .lock()
                .map_err(|_| Error::Config("access state poisoned".into()))?
                .is_some()
        {
            return Err(Error::Config(
                "disabling access requires a new instance".into(),
            ));
        }
        for route in &mut routes {
            route.access_route_id = access.as_ref().and_then(|p| p.route_id(&route.config.path));
        }
        let route_index = if base_count >= 8 {
            Some(
                routes
                    .iter()
                    .take(base_count)
                    .enumerate()
                    .map(|(i, r)| (r.config.path.clone(), i))
                    .collect(),
            )
        } else {
            None
        };
        let metric_series = config
            .routes
            .iter()
            .map(|r| {
                if config.observability.enabled {
                    resources.telemetry.series(&r.path).map(Some)
                } else {
                    Ok(None)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let unmatched_metrics = if config.observability.enabled {
            Some(resources.telemetry.series("__unmatched__")?)
        } else {
            None
        };
        // Accounting startup may have created a previously absent journal; check
        // physical aliases again before opening a best-effort telemetry writer.
        config.observability.validate(&config)?;
        let reporter = resources.telemetry.reporter(&config.observability)?;
        config.logging.validate(&config)?;
        let logs = crate::logging::Logs::prepare(&config.logging, &resources.logging)?;
        let metrics_key = config
            .observability
            .metrics_key_env
            .as_deref()
            .map(|k| secrets.get(k))
            .transpose()?;
        if let (Some(metrics), Some(portal)) = (&metrics_key, &config.portal)
            && constant_time_eq(
                metrics.as_bytes(),
                secrets.get(&portal.service_token_env)?.as_bytes(),
            )
        {
            return Err(Error::Config(
                "metrics credentials cannot equal portal service credentials".into(),
            ));
        }
        if metrics_key
            .as_ref()
            .zip(gateway_key.as_ref())
            .is_some_and(|(metrics, api)| constant_time_eq(metrics.as_bytes(), api.as_bytes()))
        {
            return Err(Error::Config(
                "metrics credentials cannot equal gateway credentials".into(),
            ));
        }

        let model_catalog = catalog::CatalogModel::prepare(&config, &registry)?;
        let federation = federation::Prepared::prepare(
            &config,
            &resources,
            sources,
            &mut routes,
            &routing,
            &http,
            federation_synthetic_entry,
        )?;
        let models_metrics = if config.observability.enabled {
            Some(resources.telemetry.series("/v1/models")?)
        } else {
            None
        };
        let mut count_metrics = std::collections::HashMap::new();
        if config.observability.enabled {
            use crate::protocol::counting::CountProtocol;
            for protocol in [
                CountProtocol::Openai,
                CountProtocol::Responses,
                CountProtocol::Anthropic,
                CountProtocol::Gemini,
                CountProtocol::Interactions,
            ] {
                if registry.adapter(protocol.name()).is_ok() {
                    count_metrics.insert(
                        protocol.name(),
                        resources.telemetry.series(protocol.label())?,
                    );
                }
            }
        }
        #[cfg(feature = "otel")]
        let otel = resources.otel.prepare(
            &config.observability.otel,
            secrets,
            resources.telemetry.clone(),
        )?;
        let has_reverse_edge = config
            .federation
            .as_ref()
            .is_some_and(|f| f.reverse.is_some());
        Ok(Arc::new_cyclic(|owner| Self {
            reverse_edge_owner: has_reverse_edge.then(|| owner.clone()),
            #[cfg(feature = "otel")]
            otel,
            logs,
            model_catalog,
            federation,
            tokenizers,
            models_label: "/v1/models".into(),
            models_metrics,
            count_metrics,
            byok: config
                .byok
                .as_ref()
                .map(|b| crate::config::PreparedByok::new(b, &config)),
            server_tools,
            routing,
            metric_series,
            unmatched_metrics,
            unmatched_label: "__unmatched__".into(),
            metrics_key,
            reporter,
            route_index,
            access_lane,
            access,
            portal,
            pool: previous
                .filter(|old| {
                    old.config.buffer_size == config.buffer_size
                        && old.config.cached_buffers == config.cached_buffers
                })
                .map(|old| old.pool.clone())
                .unwrap_or_else(|| BufferPool::new(config.buffer_size, config.cached_buffers)),
            resources,
            route_limit,
            reading_limit,
            upstream_limit,
            config,
            registry,
            gemini_replay: routes.iter().any(|route| route.upstream.name() == "gemini"),
            routes,
            http,
            gateway_key,
            live_webrtc,
            media_store,
            media_admission,
        }))
    }
    pub async fn handle<B>(
        self: Arc<Self>,
        req: Request<B>,
        observer: Option<Arc<dyn crate::Observer>>,
    ) -> std::result::Result<Response<WireBody>, Infallible>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        let id = REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        if matches!(
            req.uri().path(),
            crate::config::federation::INFERENCE | crate::config::federation::RESPONSES_INFERENCE
        ) && self
            .config
            .federation
            .as_ref()
            .is_some_and(|f| f.chat_opener.is_some())
        {
            // Cover every return path, including early errors, before any wire
            // logging or peer-controlled response processing.
            let mut req = req;
            let channel = Arc::new(sealed_chat::Channel::new(observer));
            req.extensions_mut().insert(channel.clone());
            let response = self
                .handle_inner(req, Some(channel.clone()), id, None)
                .await?;
            return Ok(channel.seal(response));
        }
        let Some(log) = self.logs.begin_request(&req, id) else {
            return self.handle_inner(req, observer, id, None).await;
        };
        let req = req.map(|body| log.request_body(body));
        // This private state has exactly one engine owner. Move it through the
        // internal call chain instead of boxing it in Extensions, looking it up
        // three times and cloning it again into the response lifecycle.
        let response = self
            .handle_inner(req, observer, id, Some(log.state()))
            .await?;
        Ok(log.response(response))
    }
    async fn handle_inner<B>(
        self: Arc<Self>,
        req: Request<B>,
        observer: Option<Arc<dyn crate::Observer>>,
        id: u64,
        log_state: Option<Arc<crate::logging::RequestLogState>>,
    ) -> std::result::Result<Response<WireBody>, Infallible>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        use crate::config::federation::{CATALOG, INFERENCE, RESPONSES_INFERENCE, TUNNEL};
        if req.uri().path() == TUNNEL {
            let mut response = self.federation.as_ref().map_or_else(
                || {
                    Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(full(Bytes::new()))
                        .expect("static response")
                },
                |f| {
                    f.upgrade(&self, req)
                        .unwrap_or_else(|e| error_response(&e, None))
                },
            );
            response
                .headers_mut()
                .insert("x-request-id", crate::logging::request_id_header(id));
            return Ok(response);
        }
        if req.uri().path() == CATALOG {
            let (parts, body) = req.into_parts();
            drop(body);
            let mut response = if parts.method == http::Method::GET {
                self.peer_catalog(parts)
                    .await
                    .unwrap_or_else(|error| error_response(&error, None))
            } else {
                Response::builder()
                    .status(StatusCode::METHOD_NOT_ALLOWED)
                    .header(header::ALLOW, "GET")
                    .body(full(Bytes::new()))
                    .expect("static response")
            };
            response
                .headers_mut()
                .insert("x-request-id", crate::logging::request_id_header(id));
            return Ok(response);
        }
        let (req, peer_index) = if matches!(req.uri().path(), INFERENCE | RESPONSES_INFERENCE) {
            let mut req = req;
            let index = match self.peer_inference(&mut req) {
                Ok(index) => index,
                Err(error) => {
                    let mut response = error_response(&error, None);
                    response
                        .headers_mut()
                        .insert("x-request-id", crate::logging::request_id_header(id));
                    return Ok(response);
                }
            };
            (req, Some(index))
        } else {
            (req, None)
        };
        if let Some(live) = self.live_webrtc.as_deref()
            && let Some(endpoint) =
                live_webrtc::Endpoint::for_request(req.method(), req.uri().path())
        {
            return Ok(Box::pin(live.handle(&self, endpoint, req, id)).await);
        }
        #[cfg(feature = "otel")]
        let mut req = req;
        let index = peer_index.or_else(|| {
            self.route_index.as_ref().map_or_else(
                || {
                    self.routes
                        .iter()
                        .take(self.config.routes.len())
                        .position(|r| r.config.path == req.uri().path())
                },
                |index| index.get(req.uri().path()).copied(),
            )
        });
        let index = index.or_else(|| {
            self.routes
                .iter()
                .take(self.config.routes.len())
                .position(|r| {
                    r.client.operation().is_some()
                        && (crate::protocol::operations::resource_id(
                            &r.config.path,
                            req.uri().path(),
                        )
                        .is_some()
                            || (r
                                .client
                                .operation()
                                .is_some_and(|s| s.name == "veo-video-get")
                                && crate::protocol::operations::veo_resource_id(
                                    &r.config.path,
                                    req.uri().path(),
                                )
                                .is_some()))
                })
        });
        let is_models = req.uri().path() == "/v1/models";
        let count_endpoint = crate::protocol::counting::CountEndpoint::parse(req.uri().path());
        let reports = observer.as_ref().is_some_and(|o| o.reports_enabled());
        let trace = if self.config.observability.trace_context
            && !(self.config.observability.otel.enabled
                && self.config.observability.otel.traces.enabled)
        {
            crate::telemetry::TraceContext::from_parent(
                req.headers()
                    .get("traceparent")
                    .and_then(|v| v.to_str().ok()),
            )
        } else {
            None
        };
        let mut observation =
            if self.config.observability.enabled || reports || self.reporter.is_some() {
                Some(crate::telemetry::Observation::new_at(
                    id,
                    if let Some(endpoint) = count_endpoint
                        .as_ref()
                        .ok()
                        .and_then(|value| value.as_ref())
                    {
                        Arc::from(endpoint.protocol.label())
                    } else if is_models {
                        self.models_label.clone()
                    } else {
                        index
                            .map(|i| self.routes[i].label.clone())
                            .unwrap_or_else(|| self.unmatched_label.clone())
                    },
                    trace,
                    if let Some(endpoint) = count_endpoint
                        .as_ref()
                        .ok()
                        .and_then(|value| value.as_ref())
                    {
                        self.count_metrics.get(endpoint.protocol.name()).cloned()
                    } else if is_models {
                        self.models_metrics.clone()
                    } else {
                        index
                            .and_then(|i| self.metric_series[i].clone())
                            .or_else(|| self.unmatched_metrics.clone())
                    },
                    self.access_lane,
                    if reports { observer.clone() } else { None },
                    self.config.observability.usage,
                    log_state.as_ref().and_then(|s| s.origin()),
                ))
            } else {
                None
            };
        if let Some(o) = &mut observation {
            o.report.byok = index.is_some_and(|i| self.routes[i].byok);
            o.reporter = self.reporter.clone();
            #[cfg(feature = "otel")]
            if let Some(runtime) = &self.otel {
                // Only the ordinary native, single-dispatch route starts owned.
                // Stream metadata is checked before dispatch and promotes with
                // the same admission credit, original trace IDs and timestamps.
                let owned = matches!(count_endpoint, Ok(None))
                    && !is_models
                    && self.server_tools.is_none()
                    && self.access.is_none()
                    && self.portal.is_none()
                    && index.is_some_and(|i| {
                        let r = &self.routes[i];
                        !r.byok
                            && !self.routing.has_path(i)
                            && r.config.filters.is_empty()
                            && r.client.operation().is_none()
                            && r.upstream.operation().is_none()
                            && r.config.client_protocol == r.config.upstream_protocol
                            && r.client.builtin_protocol().is_some()
                            && r.upstream.builtin_protocol().is_some()
                            && !r.client.asynchronous()
                            && !r.upstream.asynchronous()
                    });
                let protocol = index
                    .map(|i| self.routes[i].config.client_protocol.as_str())
                    .unwrap_or("");
                let (trace, admitted) = if owned {
                    let request = crate::telemetry::otel::OwnedRequest::new(
                        runtime.clone(),
                        o.report.route.clone(),
                        req.method(),
                        req.headers(),
                        id,
                        protocol,
                        (
                            o.start(),
                            std::time::SystemTime::UNIX_EPOCH
                                + Duration::from_nanos(o.report.started_unix_nanos),
                        ),
                    );
                    let result = (request.trace(), request.admitted());
                    o.owned = Some(request);
                    result
                } else {
                    let request = crate::telemetry::otel::RequestObservation::new(
                        runtime.clone(),
                        o.report.route.clone(),
                        req.method(),
                        req.headers(),
                        id,
                        protocol,
                    );
                    let result = (request.trace(), request.admitted());
                    req.extensions_mut().insert(request.clone());
                    o.otel = Some(request);
                    result
                };
                if !admitted {
                    o.usage_enabled = false;
                    o.report.error = Some("observation_overflow");
                }
                if runtime.config.traces.enabled {
                    o.report.trace = trace;
                }
                if let Some(log) = &log_state {
                    log.set_trace(trace);
                }
            }
        }
        #[cfg(feature = "otel")]
        let otel_request = observation.as_ref().and_then(|o| o.otel.clone());
        if !matches!(count_endpoint.as_ref(), Ok(None)) {
            let protocol = count_endpoint
                .as_ref()
                .ok()
                .and_then(|v| v.as_ref())
                .and_then(|v| self.registry.adapter(v.protocol.name()).ok());
            let result = match count_endpoint {
                Ok(Some(endpoint)) => self.clone().count_tokens(endpoint, req).await,
                Err(error) => Err(error),
                Ok(None) => unreachable!(),
            };
            let mut response = match result {
                Ok(response) => response,
                Err(error) => {
                    if let Some(o) = &mut observation {
                        o.error(&error);
                    }
                    error_response(&error, protocol.as_deref())
                }
            };
            if let Some(o) = &mut observation {
                o.report.status = response.status().as_u16();
                o.report.phase = if response.status().is_success() {
                    "completed"
                } else {
                    "failed"
                };
            }
            response
                .headers_mut()
                .insert("x-request-id", crate::logging::request_id_header(id));
            return Ok(observe_response(response, &mut observation));
        }
        if is_models {
            let (parts, body) = req.into_parts();
            drop(body); // Discovery never polls request bodies.
            let mut response = match self.list_models(&parts).await {
                Ok(response) => response,
                Err(error) => {
                    if let Some(o) = &mut observation {
                        o.error(&error);
                    }
                    error_response(&error, None)
                }
            };
            if let Some(o) = &mut observation {
                o.report.status = response.status().as_u16();
                o.report.phase = if response.status().is_success() {
                    "completed"
                } else {
                    "failed"
                };
            }
            response
                .headers_mut()
                .insert("x-request-id", crate::logging::request_id_header(id));
            return Ok(observe_response(response, &mut observation));
        }
        let Some(index) = index else {
            if let Some(o) = &mut observation {
                o.report.status = 404;
                o.report.phase = "failed";
                o.report.error = Some("route_not_found");
            }
            let response = Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header("x-request-id", crate::logging::request_id_header(id))
                .body(full(Bytes::from_static(b"not found")))
                .expect("static response");
            return Ok(observe_response(response, &mut observation));
        };
        let protocol = self.routes[index].client.clone();
        if protocol
            .operation()
            .is_some_and(|s| s.speech_websocket().is_some())
        {
            return Ok(observe_response(
                match self
                    .clone()
                    .speech_websocket(index, req, &mut observation, observer, id)
                    .await
                {
                    Ok(response) => {
                        if let Some(o) = &mut observation {
                            o.report.status = response.status().as_u16();
                            o.report.phase = if response.status().is_success() {
                                "completed"
                            } else {
                                "failed"
                            };
                        }
                        response
                    }
                    Err(error) => {
                        if let Some(o) = &mut observation {
                            o.error(&error);
                        }
                        error_response(&error, Some(protocol.as_ref()))
                    }
                },
                &mut observation,
            ));
        }
        if protocol.websocket_protocol().is_some()
            || (self
                .config
                .websocket
                .responses_paths
                .contains(&self.routes[index].config.path)
                && req.headers().contains_key(header::UPGRADE))
        {
            return Ok(observe_response(
                match self
                    .clone()
                    .websocket(index, req, &mut observation, observer, id)
                    .await
                {
                    Ok(response) => {
                        if let Some(o) = &mut observation {
                            o.report.status = response.status().as_u16();
                            o.report.phase = if response.status().is_success() {
                                "completed"
                            } else {
                                "failed"
                            };
                        }
                        response
                    }
                    Err(error) => {
                        if let Some(o) = &mut observation {
                            o.error(&error);
                        }
                        error_response(&error, Some(protocol.as_ref()))
                    }
                },
                &mut observation,
            ));
        }
        let result = self
            .clone()
            .proxy(index, req, observer, &mut observation, id, log_state)
            .await;
        let mut response = match result {
            Ok(response) => {
                if let Some(o) = &mut observation {
                    o.report.status = response.status().as_u16();
                    o.report.phase = if response.status().is_success() {
                        "completed"
                    } else {
                        "failed"
                    };
                }
                response
            }
            Err(error) => {
                if let Some(o) = &mut observation {
                    o.error(&error);
                }
                // Correlate generic client errors without logging raw provider
                // bodies, generated content, URLs or credential-bearing errors.
                let failure = match &error {
                    Error::Protocol(_) => "response_protocol_or_conversion",
                    Error::Http(_) => "upstream_transport",
                    Error::Upstream { .. } => "upstream_http",
                    Error::UpstreamLimit(_) => "upstream_response_limit",
                    _ => "request_or_gateway",
                };
                tracing::warn!(request_id=id,kind=?error.status(),failure,"request rejected or upstream failed");
                error_response(&error, Some(protocol.as_ref()))
            }
        };
        if !response.headers().contains_key("x-request-id") {
            response
                .headers_mut()
                .insert("x-request-id", crate::logging::request_id_header(id));
        }
        #[cfg(feature = "otel")]
        let response = if let Some(request) = otel_request {
            response.map(|body| crate::telemetry::otel::observe_body(body, request))
        } else {
            response
        };
        Ok(observe_response(response, &mut observation))
    }
    async fn proxy<B>(
        self: Arc<Self>,
        index: usize,
        req: Request<B>,
        observer: Option<Arc<dyn crate::Observer>>,
        observation: &mut Option<crate::telemetry::Observation>,
        id: u64,
        log_state: Option<Arc<crate::logging::RequestLogState>>,
    ) -> Result<Response<WireBody>>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        let route = &self.routes[index];
        let peer = req.extensions().get::<federation::Caller>().is_some();
        if route.config.portal_models
            && crate::config::catalog_protocols::is_pending(&route.config.upstream_url)
            && !self
                .federation
                .as_ref()
                .is_some_and(|f| f.imports_at(index))
        {
            return Err(Error::Policy {
                status: StatusCode::NOT_FOUND,
                reason: "route_not_found",
                retry_after: None,
            });
        }
        let c = &self.config;
        let allowed_method = route.client.operation().map_or("POST", |s| s.method());
        if !route
            .client
            .operation()
            .map_or(req.method().as_str() == allowed_method, |s| {
                s.allows_method(req.method().as_str())
            })
        {
            return Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header(
                    header::ALLOW,
                    route
                        .client
                        .operation()
                        .map_or(allowed_method, |s| s.allow()),
                )
                .body(full(Bytes::new()))
                .expect("static response"));
        }
        let mut access = if let Some(plan) = &self.access {
            plan.admit_peer(req.extensions().get::<crate::access::TransportPeer>())
                .map_err(crate::access::Rejection::error)?;
            let key = plan
                .authenticate_index(req.headers(), route.access_route_id)
                .map_err(crate::access::Rejection::error)?;
            if let Some(o) = observation {
                let (tenant, credential) = plan.identity(key);
                o.report.tenant_id = Some(tenant);
                o.report.credential_id = Some(credential);
            }
            Some(RequestTicket::Local(Box::new(
                plan.begin(key).map_err(crate::access::Rejection::error)?,
            )))
        } else if let Some(portal) = &self.portal {
            Some(RequestTicket::Portal(Box::new(
                portal
                    .authenticate(
                        req.headers(),
                        &route.config.client_protocol,
                        &route.config.path,
                        req.extensions()
                            .get::<crate::access::TransportPeer>()
                            .map(|p| p.0),
                    )
                    .await?,
            )))
        } else {
            None
        };
        if let Some(key) = &self.gateway_key
            && !peer
        {
            // Same dialect rule as portal credentials: Bearer everywhere,
            // native headers (x-goog-api-key / x-api-key) per entry protocol.
            let supplied =
                crate::access::client_credential(req.headers(), &route.config.client_protocol);
            if !supplied.is_some_and(|s| constant_time_eq(s.as_bytes(), key.as_bytes())) {
                return Ok(Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(full(Bytes::from_static(b"unauthorized")))
                    .expect("static response"));
            }
        }
        let byok = if route.byok_exposed && !peer {
            let prepared = self.byok.as_ref().expect("prepared BYOK");
            if route.byok
                && !self
                    .federation
                    .as_ref()
                    .is_some_and(|f| f.imports_at(index))
            {
                // The direct channel has no static fallback: the key is required.
                Some(prepared.credential(req.headers())?)
            } else {
                // Mixed/routed paths read the key only when offered; a missing
                // header just narrows selection to static channels.
                prepared.optional_credential(req.headers())?
            }
        } else {
            None
        };
        if route.client.operation().is_none()
            && !req
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| {
                    s.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                })
        {
            return Err(Error::Invalid(
                "Content-Type must be application/json".into(),
            ));
        }
        if let Some(spec) = route.client.operation()
            && req.method() == http::Method::POST
        {
            let ct = req
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            if route.s3_audio && !ct.eq_ignore_ascii_case("application/json") {
                return Err(Error::Unsupported("S3 audio route requires a JSON file.object reference; upload directly to its presigned S3 URL".into()));
            }
            if !(ct.eq_ignore_ascii_case("application/json")
                || spec.upload() && ct.eq_ignore_ascii_case("multipart/form-data"))
            {
                return Err(Error::Invalid(
                    "operation requires JSON or its supported multipart upload".into(),
                ));
            }
        }
        if req
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
        {
            return Err(Error::Invalid(
                "compressed requests are not supported".into(),
            ));
        }
        if req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > c.max_request_bytes as u64)
        {
            return Err(Error::Limit("request body bytes"));
        }
        let mut ctx = RequestContext::new(id, route.config.path.clone());
        if let Some(host) = req.extensions().get::<crate::HostContext>() {
            ctx.metadata = host.metadata.clone();
        }
        if let (Some(access), Some(o)) = (&access, observation.as_mut()) {
            let (tenant, key) = access.identity();
            o.report.tenant_id = Some(tenant);
            o.report.credential_id = Some(key);
        }
        let routing_identity = self.routing.request_identity(
            access.as_ref().map(|a| a.identity()),
            req.extensions().get::<crate::RoutingIdentity>(),
            byok.as_ref().map(|c| c.key()),
        );
        let manual_channel = if let Some(header) = self.routing.manual_header() {
            let mut values = req.headers().get_all(header).iter();
            let value = values.next();
            if values.next().is_some() {
                return Err(Error::Invalid("duplicate manual channel header".into()));
            }
            value
                .map(|v| {
                    let id = v
                        .to_str()
                        .map_err(|_| Error::Invalid("invalid manual channel".into()))?;
                    if id.is_empty()
                        || id.len() > 128
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                    {
                        return Err(Error::Invalid("invalid manual channel".into()));
                    }
                    Ok(id.to_owned())
                })
                .transpose()?
        } else {
            None
        };
        let mut slot = Some(Lifecycle {
            log_state,
            byok,
            byok_active: false,
            upstream_complete: false,
            server_tool_run: false,
            manual_channel,
            routing_identity,
            credential_attempts: req
                .extensions()
                .get::<crate::routing::CredentialAttempts>()
                .cloned(),
            credentials: req
                .extensions()
                .get::<crate::routing::CredentialOrder>()
                .cloned(),
            server_tool_resources: None,
            observation: observation.take(),
            schedule: None,
            deployment: None,
            access: access.take(),
            ctx,
            filters: self.registry.filters(&route.config.filters)?,
            _permit: None,
            _scopes: smallvec::SmallVec::new(),
            _body_budget: self.resources.bodies.lease(),
            observer,
        });
        let cancellation = slot
            .as_ref()
            .and_then(|life| life.access.as_ref())
            .and_then(RequestTicket::delegation_stop);
        let result = if let Some(stop) = &cancellation {
            tokio::select! {biased;_=stop.cancelled()=>Err(Error::Policy{status:StatusCode::UNAUTHORIZED,reason:"delegation_expired_or_revoked",retry_after:None}),result=self.execute(index,req,&mut slot)=>result}
        } else {
            self.execute(index, req, &mut slot).await
        };
        let result = result.map(|mut response| {
            if let Some(stop) = cancellation {
                let body = std::mem::replace(response.body_mut(), full(Bytes::new()));
                *response.body_mut() = body::delegated_body(body, stop);
            }
            response
        });
        if let Err(error) = &result
            && let Some(life) = slot.as_mut()
        {
            let _ = life.ctx.state.advance(Phase::Failed);
            if let Some(o) = &mut life.observation {
                o.error(error);
            }
        }
        result
    }
    async fn execute<B>(
        self: Arc<Self>,
        index: usize,
        req: Request<B>,
        slot: &mut Option<Lifecycle>,
    ) -> Result<Response<WireBody>>
    where
        B: HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        let route = &self.routes[index];
        let c = &self.config;
        let peer = req.extensions().get::<federation::Caller>().copied();
        let federated = self
            .federation
            .as_ref()
            .filter(|f| peer.is_some() || f.imports_at(index) || f.imports_conversion_at(route));
        let reading_scope = route.reading_admission.acquire(self.reading_limit)?;
        let reading = self
            .resources
            .reading
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let mut request_budget = self.resources.bodies.lease();
        let life = slot.as_mut().expect("request lifecycle");
        let id = life.ctx.id;
        life.ctx.state.advance(Phase::Reading)?;
        let mut operation_head = route
            .client
            .operation()
            .map(|spec| operations::RequestHead::new(&req, spec))
            .transpose()?;
        let (parts, body) = req.into_parts();
        let chat_proof = parts.extensions.get::<federation::ChatProof>().cloned();
        let sealed = parts.extensions.get::<Arc<sealed_chat::Channel>>().cloned();
        let manual_requested = self.routing.manual_requested(&parts.headers);
        let replay_identity = self
            .gemini_replay
            .then(|| gemini_history::request_identity(&parts.headers));
        let client_head = (route.http_policy.is_some()
            || route.config.upstream_protocol == "anthropic"
            || route.config.client_protocol == "anthropic"
            || self.routing.has_path(index))
        .then_some((parts.uri, parts.headers));
        drop(parts.extensions);
        let mut body = Box::pin(body);
        let mut lease = self.pool.checkout();
        timeout(Duration::from_secs(c.body_timeout_secs), async {
            while let Some(frame) = body.frame().await {
                let frame =
                    frame.map_err(|_| Error::Invalid("incomplete HTTP request body".into()))?;
                if let Ok(bytes) = frame.into_data() {
                    if lease.data_mut().len().saturating_add(bytes.len()) > c.max_request_bytes {
                        return Err(Error::Limit("request body bytes"));
                    }
                    request_budget.resize(lease.data_mut().len() + bytes.len())?;
                    lease.data_mut().extend_from_slice(&bytes);
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::Timeout("request body"))??;
        if let Some(caller) = peer {
            if let Some(opener) = c.federation.as_ref().and_then(|f| f.chat_opener.as_ref()) {
                let denied = || Error::Policy {
                    status: StatusCode::FORBIDDEN,
                    reason: "federation_chat_denied",
                    retry_after: None,
                };
                let proof = chat_proof.as_ref().ok_or_else(denied)?;
                let channel = sealed.as_ref().ok_or_else(denied)?;
                let opened = timeout(
                    Duration::from_secs(c.body_timeout_secs),
                    opener.open(&proof.0, lease.data_mut()),
                )
                .await
                .ok()
                .flatten()
                .ok_or_else(denied)?;
                if opened.json.len() > c.max_request_bytes {
                    return Err(Error::Limit("request body bytes"));
                }
                channel.key.set(opened.response_key).map_err(|_| denied())?;
                request_budget.resize(opened.json.len())?;
                lease.data_mut().clear();
                lease.data_mut().extend_from_slice(&opened.json);
            }
            if let Some(gate) = c
                .federation
                .as_ref()
                .and_then(|f| f.chat_authorizer.as_ref())
            {
                let accepted = match chat_proof {
                    Some(proof) => timeout(
                        Duration::from_secs(c.body_timeout_secs),
                        gate.authorize(&proof.0, lease.data_mut()),
                    )
                    .await
                    .unwrap_or(false),
                    None => false,
                };
                if !accepted {
                    return Err(Error::Policy {
                        status: StatusCode::FORBIDDEN,
                        reason: "federation_chat_denied",
                        retry_after: None,
                    });
                }
            }
            caller.validate_request(lease.data_mut())?;
        }
        drop(reading);
        drop(reading_scope);
        if let Some(access) = &mut life.access {
            access.end_reading()?;
        }
        // A partial/slow upload never reserves an upstream execution slot.
        life._scopes
            .push(route.admission.acquire(self.route_limit)?);

        life._permit = Some(
            self.resources
                .inflight
                .clone()
                .try_acquire_owned()
                .map_err(|_| Error::Busy)?,
        );
        if let Some(o) = &mut life.observation {
            o.report.request_bytes = lease.data_mut().len() as u64;
        }
        if self.routing.has_path(index)
            && let Some(head) = operation_head.take()
        {
            let model = if !route.config.portal_models && route.client.name() == "openai-images" {
                let default = route.effective_model.as_deref().expect("fixed image model");
                crate::json::raw::model_or(lease.data_mut(), default)?.into_owned()
            } else {
                operations::public_model(&head, lease.data_mut())?
            };
            if let Some(credential) = life.byok.as_mut() {
                self.byok.as_ref().expect("BYOK").bind_request(
                    credential,
                    &route.config.path,
                    &model,
                )?;
            }
            let (selected, deployment, scope) = self
                .select_transport(
                    index,
                    &model,
                    life.access.as_ref(),
                    life.byok.as_ref(),
                    life.routing_identity,
                    life.manual_channel.as_deref(),
                )
                .await?;
            life.deployment = deployment;
            if let Some(scope) = scope {
                life._scopes.push(scope);
            }
            life.ctx.client_model = model;
            let chosen = &self.routes[selected];
            life.byok_active = chosen.byok;
            if let Some(ticket) = life.access.as_mut() {
                ticket.bind_runtime_channel(chosen.portal_channel.clone());
                ticket.bind_supplier(
                    chosen.urls[0].as_str(),
                    chosen.effective_model.as_deref().unwrap_or(""),
                );
            }
            return if chosen
                .upstream
                .operation()
                .is_some_and(|s| s.speech_websocket().is_some())
            {
                self.clone()
                    .execute_speech_bridge(selected, head, lease, request_budget, slot)
                    .await
            } else {
                self.clone()
                    .execute_operation(selected, head, lease, request_budget, slot)
                    .await
            };
        }
        if let Some(credential) = life.byok.as_mut() {
            let original_model = if self.routing.has_path(index) {
                if let Some(meta) = &route.path_metadata {
                    meta.model.clone()
                } else if route.client.builtin_protocol().is_some() {
                    crate::json::raw::scan(lease.data_mut(), None)?
                        .model
                        .into_owned()
                } else {
                    let input = crate::json::from_slice(lease.data_mut())?;
                    if route.client.asynchronous() {
                        route
                            .client
                            .request_metadata_async(&input, &route.config.path)
                            .await?
                            .model
                    } else {
                        route
                            .client
                            .request_metadata(&input, &route.config.path)?
                            .model
                    }
                }
            } else {
                String::new()
            };
            self.byok.as_ref().expect("prepared BYOK").bind_request(
                credential,
                &route.config.path,
                &original_model,
            )?;
        }
        if let Some(head) = operation_head {
            if route
                .upstream
                .operation()
                .is_some_and(|s| s.speech_websocket().is_some())
            {
                return self
                    .clone()
                    .execute_speech_bridge(index, head, lease, request_budget, slot)
                    .await;
            }
            return self
                .clone()
                .execute_operation(index, head, lease, request_budget, slot)
                .await;
        }
        if self.access.is_some() || self.portal.is_some() {
            crate::json::with_slice(
                lease.data_mut(),
                crate::protocol::media::reject_shared_references,
            )?;
        }
        let chat_surface = matches!(
            route.client.name(),
            "openai" | "openai-responses" | "anthropic" | "gemini" | "gemini-interactions"
        );
        let (without_reasoning, required_reasoning) = if chat_surface
            && (!c.retired_model_prefixes.is_empty()
                || (route.client.name() == "openai"
                    && (!c.chat_completions_tools_without_reasoning.is_empty()
                        || !c.chat_completions_required_reasoning.is_empty())))
        {
            let request_model = crate::json::raw::model_or(lease.data_mut(), "")?;
            let path_model = route.path_metadata.as_ref().map(|meta| meta.model.as_str());
            if c.is_retired_model(&request_model)
                || path_model.is_some_and(|model| c.is_retired_model(model))
            {
                return Err(Error::Policy {
                    status: StatusCode::NOT_FOUND,
                    reason: "model_retired",
                    retry_after: None,
                });
            }
            if route.client.name() == "openai" && !request_model.is_empty() {
                let required = c
                    .chat_completions_required_reasoning
                    .iter()
                    .any(|model| model == request_model.as_ref());
                let without = !required
                    && c.chat_completions_tools_without_reasoning
                        .iter()
                        .any(|model| model == request_model.as_ref());
                (without, required)
            } else {
                (false, false)
            }
        } else {
            (false, false)
        };
        let normalize_chat = without_reasoning || required_reasoning;
        let request_filters = normalize_chat || life.filters.iter().any(|f| f.needs_request_json());
        let peer_original_model = if let Some(peer) = peer
            && request_filters
        {
            let model = crate::json::raw::scan(lease.data_mut(), None)?
                .model
                .into_owned();
            federated.expect("prepared peer").allowed(peer, &model)?;
            Some(model)
        } else {
            None
        };
        let native_identity = route
            .client
            .passthrough_metadata(lease.data_mut(), &route.config.path)?;
        if native_identity.is_some()
            && (route.config.upstream_model.is_some()
                || route.config.client_protocol != route.config.upstream_protocol
                || request_filters
                || self.routing.has_path(index))
        {
            return Err(Error::Unsupported("native agent requests require a fixed same-protocol route without model aliases, model routing or request hooks".into()));
        }
        let mut filtered_input = if request_filters {
            let mut input: Value = crate::json::from_mut_slice(lease.data_mut())?;
            if !input.is_object() {
                return Err(Error::Invalid("request JSON must be object".into()));
            }
            for filter in &mut life.filters {
                if filter.needs_request_json() {
                    if filter.asynchronous() {
                        filter.on_request_async(&mut life.ctx, &mut input).await?;
                    } else {
                        filter.on_request(&mut life.ctx, &mut input)?;
                    }
                }
            }
            if !input.is_object() {
                return Err(Error::Invalid("plugin request must remain object".into()));
            }
            if normalize_chat {
                let body = input.as_object_mut().expect("validated object");
                if let Some(limit) = body.remove("max_tokens") {
                    body.entry("max_completion_tokens").or_insert(limit);
                }
                let disabled = body
                    .remove("thinking")
                    .is_some_and(|thinking| thinking["type"].as_str() == Some("disabled"));
                let functions = body
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| {
                        tools
                            .iter()
                            .any(|tool| tool["type"].as_str() == Some("function"))
                    });
                if without_reasoning && (disabled || functions) {
                    body.remove("reasoning");
                    body.insert("reasoning_effort".into(), json!("none"));
                }
                if required_reasoning
                    && (disabled
                        || body.get("reasoning_effort").and_then(Value::as_str) == Some("none"))
                {
                    body.remove("reasoning");
                    body.insert("reasoning_effort".into(), json!("low"));
                }
                if body.get("reasoning_effort").and_then(Value::as_str) != Some("none")
                    && body
                        .get("temperature")
                        .is_some_and(|value| value.as_f64() != Some(1.0))
                {
                    // Preserve the requested reasoning level with the supported default sampler.
                    body.remove("temperature");
                }
            }
            Some(input)
        } else {
            None
        };
        if let Some(caller) = peer
            && let Some(input) = &filtered_input
        {
            caller.validate_value(input)?;
        }
        if (self.access.is_some() || self.portal.is_some())
            && let Some(input) = &filtered_input
        {
            crate::protocol::media::reject_shared_references(crate::json::Ref::Compat(input))?;
        }
        #[cfg(feature = "protocol-gemini")]
        if route.client.name() == "gemini-interactions"
            && let Some(input) = &filtered_input
            && input.get("agent").is_some()
        {
            return Err(Error::Unsupported(
                "request hooks cannot introduce native agent execution".into(),
            ));
        }
        if let Some(tools) = &self.server_tools
            && (tools.wants_request(&route.config.path, lease.data_mut())
                || filtered_input
                    .as_ref()
                    .is_some_and(|v| v.get("_restai").is_some())
                    && tools.wants_request(&route.config.path, b"_restai"))
        {
            if peer.is_some() {
                return Err(Error::Unsupported(
                    "server tools are unavailable on federation calls".into(),
                ));
            }
            if let Some(federation) = federated {
                let model = match filtered_input.as_ref() {
                    Some(input) => std::borrow::Cow::Borrowed(
                        input.get("model").and_then(Value::as_str).unwrap_or(""),
                    ),
                    None => crate::json::raw::model_or(lease.data_mut(), "")?,
                };
                if federation.imported_route(&self, index, &model)?.is_some() {
                    return Err(Error::Unsupported(
                        "server tools are unavailable on federation calls".into(),
                    ));
                }
            }
            let mut input = if let Some(input) = filtered_input.take() {
                input
            } else {
                crate::json::from_slice(lease.data_mut())?
            };
            let selection = tools.select(
                &route.config.path,
                &mut input,
                life.access.as_ref().map(|a| a.identity()),
            )?;
            if let Some(selection) = selection {
                if let Some(meta) = &route.path_metadata {
                    input["model"] = json!(meta.model);
                    input["stream"] = json!(meta.stream);
                }
                // Fixed MCP routes have a known destination. Do not infer an
                // output ceiling or allow hosted tools alongside the MCP catalog.
                if !self.routing.has_path(index)
                    && route.compatible_conversion(c.strict_protocol_conversion)
                {
                    let conversion = Conversion::prepare(
                        route.client.name(),
                        Some(route.upstream.name()),
                        &mut input,
                    )?;
                    if conversion.uses_hosted_tools() || conversion.synthesized_limit() {
                        return Err(Error::Invalid(
                            "server_tools requires an explicit output limit and no client hosted tools".into(),
                        ));
                    }
                }
                let request = route.client.decode_request(input)?;
                drop(lease);
                drop(request_budget);
                return self
                    .clone()
                    .execute_server_tools(index, selection, request, slot)
                    .await;
            }
            filtered_input = Some(input);
        }
        let mut routing_canonical = if self.routing.has_path(index)
            && (route.client.builtin_protocol().is_none() || route.client.asynchronous())
        {
            let input = if let Some(input) = filtered_input.take() {
                input
            } else {
                crate::json::from_mut_slice(lease.data_mut())?
            };
            Some(if route.client.asynchronous() {
                route.client.decode_request_async(input).await?
            } else {
                route.client.decode_request(input)?
            })
        } else {
            None
        };
        let mut routing_scan = None;
        let has_routing = self.routing.has_path(index);
        let mut imported = false;
        let mut peer_group = false;
        let mut peer_permit = None;
        let mut retry_output_cap = None;
        let mut peer_alias = None;
        let mut peer_request_fields = None;
        let selected = if has_routing || federated.is_some() {
            let input_bytes: &[u8] = lease.data_mut();
            let filtered_metadata = if let Some(canonical) = &routing_canonical {
                Some(crate::protocol::RequestMetadata {
                    model: canonical.model.clone(),
                    stream: canonical.stream,
                    include_usage: canonical.include_usage,
                })
            } else if let Some(input) = &filtered_input {
                Some(if route.client.asynchronous() {
                    route
                        .client
                        .request_metadata_async(input, &route.config.path)
                        .await?
                } else {
                    route.client.request_metadata(input, &route.config.path)?
                })
            } else {
                None
            };
            let scanned = if filtered_metadata.is_none() && route.path_metadata.is_none() {
                Some(crate::json::raw::scan(input_bytes, None)?)
            } else {
                None
            };
            let model = filtered_metadata
                .as_ref()
                .or(route.path_metadata.as_ref())
                .map(|m| m.model.as_str())
                .or_else(|| scanned.as_ref().map(|m| m.model.as_ref()))
                .expect("routing metadata");
            let mut allowed = None;
            let mut remote = None;
            if let Some(federation) = federated {
                if let Some(peer) = peer {
                    if peer_original_model
                        .as_deref()
                        .is_some_and(|original| original != model)
                    {
                        return Err(Error::Invalid(
                            "request hooks cannot change a federated model".into(),
                        ));
                    }
                    allowed = Some(federation.allowed(peer, model)?);
                } else {
                    remote = federation.imported_route(&self, index, model)?;
                }
            }
            if let Some(remote) = remote {
                imported = true;
                peer_permit = Some(remote.permit);
                peer_alias = remote.alias;
                peer_request_fields = remote.request_fields;
                routing_scan = scanned.map(crate::json::raw::Metadata::into_owned);
                remote.route
            } else if !has_routing {
                if allowed.is_some_and(|routes| !routes.contains(&index)) {
                    return Err(Error::Policy {
                        status: StatusCode::NOT_FOUND,
                        reason: "federation_model_not_shared",
                        retry_after: None,
                    });
                }
                if !request_filters
                    && route.config.client_protocol == route.config.upstream_protocol
                {
                    routing_scan = scanned.map(crate::json::raw::Metadata::into_owned);
                }
                index
            } else {
                let output_cap = if self.routing.has_token_limits(index) {
                    if let Some(canonical) = &routing_canonical {
                        canonical.max_tokens
                    } else if let Some(input) = &filtered_input {
                        route.client.output_limit(crate::json::Ref::Compat(input))
                    } else {
                        crate::json::with_slice(input_bytes, |v| Ok(route.client.output_limit(v)))?
                    }
                } else {
                    None
                };
                retry_output_cap = output_cap;
                // BYOK channels only take requests that actually carry a caller
                // key; otherwise they stay out of the candidate set entirely.
                let byok_blocked = AtomicBool::new(false);
                peer_group = self.routing.peer_group(index, model);
                let catalogs =
                    peer_group.then(|| federation::Catalogs::for_group(&self, index, model));
                let unavailable_peer = AtomicBool::new(false);
                let resolved = self
                    .routing
                    .resolve_request(
                        crate::routing::RoutingRequest {
                            index,
                            model,
                            output_cap,
                            identity: life.routing_identity,
                            observer: life.observer.as_ref(),
                            order: life.credentials.as_ref().map(|c| c.deployments.as_slice()),
                            manual: life.manual_channel.as_deref(),
                            manual_requested,
                            stream: route.config.stream.unwrap_or_else(|| {
                                filtered_metadata
                                    .as_ref()
                                    .or(route.path_metadata.as_ref())
                                    .map(|m| m.stream)
                                    .or_else(|| scanned.as_ref().map(|m| m.stream))
                                    .unwrap_or(false)
                            }),
                            session: life
                                .ctx
                                .metadata
                                .get("routing_session")
                                .and_then(Value::as_str),
                        },
                        |target| {
                            if allowed.is_some_and(|allowed| !allowed.contains(&target)) {
                                return false;
                            }
                            let target = &self.routes[target];
                            let keyed = !target.byok || life.byok.is_some();
                            if !keyed {
                                byok_blocked.store(true, Ordering::Relaxed);
                            }
                            keyed
                                && target.portal_channel.as_ref().is_none_or(|c| c.available())
                                && life.access.as_ref().is_none_or(|a| {
                                    a.allows_channel(target.authorization_model(model), target.byok)
                                        && a.allows_provider(
                                            target.authorization_model(model),
                                            target.portal_channel.as_deref(),
                                        )
                                })
                                && target.peer_provider.as_ref().is_none_or(|provider| {
                                    let available = catalogs.as_ref().is_some_and(|catalogs| {
                                        catalogs
                                            .eligible(provider, target.authorization_model(model))
                                    });
                                    if !available {
                                        unavailable_peer.store(true, Ordering::Relaxed);
                                    }
                                    available
                                })
                        },
                        |target| {
                            self.routes[target].admit_candidate(
                                catalogs.as_ref(),
                                model,
                                self.upstream_limit,
                            )
                        },
                    )
                    .await;
                let (selection, admission) = match resolved {
                    Ok(ok) => ok,
                    Err(Error::Policy {
                        status: StatusCode::FORBIDDEN,
                        reason: "no_authorized_deployment",
                        ..
                    }) if unavailable_peer.load(Ordering::Relaxed) => {
                        return Err(Error::Policy {
                            status: StatusCode::SERVICE_UNAVAILABLE,
                            reason: "no_available_deployment",
                            retry_after: Some(1),
                        });
                    }
                    // Every candidate the caller could use needs the key they did
                    // not supply; that is a caller failure, not a pool outage.
                    Err(Error::Policy { status, reason, .. })
                        if byok_blocked.load(Ordering::Relaxed)
                            && matches!(
                                (status, reason),
                                (StatusCode::SERVICE_UNAVAILABLE, "no_available_deployment")
                                    | (StatusCode::FORBIDDEN, "no_authorized_deployment")
                            ) =>
                    {
                        return Err(Error::Policy {
                            status: StatusCode::UNAUTHORIZED,
                            reason: "invalid_byok_key",
                            retry_after: None,
                        });
                    }
                    Err(e) => return Err(e),
                };
                peer_permit = admission.peer;
                life._scopes.push(admission.origin);
                if let Some(o) = &mut life.observation {
                    o.report.deployment = Some(selection.lease.id());
                    o.report.client_model = Some(selection.model.clone());
                }
                life.schedule = selection.schedule;
                life.deployment = Some(selection.lease);
                let chosen = &self.routes[selection.route];
                if chosen.config.client_protocol == chosen.config.upstream_protocol
                    && !request_filters
                    && chosen.client.builtin_protocol().is_some()
                    && !chosen.client.asynchronous()
                    && !chosen.upstream.asynchronous()
                {
                    routing_scan = scanned.map(crate::json::raw::Metadata::into_owned);
                }
                selection.route
            }
        } else {
            index
        };
        let selected_route = &self.routes[selected];
        if selected_route.peer_provider.is_some() && native_identity.is_some() {
            return Err(Error::Unsupported(
                "native agent requests cannot use federation".into(),
            ));
        }
        let imported_conversion = (imported
            && route.config.client_protocol != selected_route.config.client_protocol)
            .then(|| {
                let mut converted = selected_route.clone();
                converted.config.path.clone_from(&route.config.path);
                converted
                    .config
                    .client_protocol
                    .clone_from(&route.config.client_protocol);
                converted.config.upstream_model =
                    peer_alias.as_ref().map(|alias| alias.remote_id.to_string());
                converted.client = route.client.clone();
                converted.path_metadata = route.path_metadata.clone();
                converted.http_policy = route.http_policy.clone();
                converted.request_fields = peer_request_fields;
                converted
            });
        let route = imported_conversion.as_ref().unwrap_or(selected_route);
        // Credential binding follows the selected channel: the caller key is
        // only consumed by the channel that opted into BYOK.
        life.byok_active = route.byok;
        if let Some(o) = &mut life.observation {
            o.report.byok = life.byok_active;
        }
        // Acquire the selected origin, not the legacy placeholder's origin.
        if !has_routing || imported {
            life._scopes
                .push(route.upstream_admission.acquire(self.upstream_limit)?);
        }
        let model_in_path = route.path_metadata.is_some();
        let convert = route.config.client_protocol != route.config.upstream_protocol
            || route.client.asynchronous()
            || route.upstream.asynchronous()
            || route.client.builtin_protocol().is_none()
            || route.upstream.builtin_protocol().is_none();

        #[cfg(feature = "protocol-gemini")]
        if (self.access.is_some() || self.portal.is_some())
            && route.client.name() == "gemini-interactions"
            && !convert
        {
            // Only native passthrough can persist provider-side interactions.
            // Conversion already validates stateless semantics in its decoder;
            // it must not require callers to explicitly set store=false.
            // Use the selected channel (not a catalog entry's placeholder) and
            // the effective post-hook input so neither routing nor hooks can
            // bypass the native shared-credential ownership boundary.
            if let Some(input) = &filtered_input {
                crate::protocol::interactions::validate_shared_request(crate::json::Ref::Compat(
                    input,
                ))?;
            } else {
                crate::json::with_slice(
                    lease.data_mut(),
                    crate::protocol::interactions::validate_shared_request,
                )?;
            }
        }

        let force_upstream_usage = route.upstream.name() == "openai"
            && (life.byok_active
                || life.access.as_ref().is_some_and(|a| a.requires_metering())
                || life
                    .deployment
                    .as_ref()
                    .is_some_and(|d| d.requires_metering()));
        let mut request_owner = None;
        let replay = replay_identity
            .filter(|_| convert && route.upstream.name() == "gemini")
            .map(|identity| {
                gemini_history::Session::new(
                    self.resources.gemini_history.clone(),
                    &route.config.path,
                    &route.config.upstream_url,
                    &identity,
                    &route.headers,
                )
            });
        let mut replay_scope = None;
        let compatible = route.compatible_conversion(c.strict_protocol_conversion);
        // Financial evidence must always reach the meter as supplied by the provider.
        let compatible_response = compatible && !life.strict_metering() && !life.byok_active;
        let shared_credentials = self.access.is_some() || self.portal.is_some();
        let modern_claude = route.urls[0].host_str() == Some("api.anthropic.com");
        let mut compat = response_compat::Options::default();
        let mut local_stop = Vec::new();
        let upstream_name = route.upstream.name().to_owned();
        let client_name = route.client.name().to_owned();
        let prepare = move |session: Option<&gemini_history::Session>,
                            request: &mut crate::protocol::GenerateRequest| {
            if compatible {
                Conversion::adapt_request(&upstream_name, request, modern_claude);
            }
            let replay = if let Some(session) = session {
                session.restore(request)?;
                Some(session.scope(&request.model))
            } else {
                None
            };
            let context = crate::protocol::ResponseContext::new(&client_name, request);
            let provider_serial =
                matches!(upstream_name.as_str(), "gemini" | "gemini-interactions");
            let legacy_chat = request.legacy_function_calls;
            let serial_tools =
                legacy_chat || (provider_serial && request.parallel_tool_calls == Some(false));
            if provider_serial {
                request.parallel_tool_calls = None;
                if serial_tools
                    && !request.tools.is_empty()
                    && !request.tool_choice.as_ref().is_some_and(|c| c == "none")
                {
                    request.messages.insert(0, crate::protocol::Message {
                        role: "system".into(),
                        content: vec![crate::protocol::Content::Text(
                            "Use at most one tool in this response and wait for its result before using another tool.".into(),
                        )],
                    });
                }
            } else if legacy_chat {
                request.parallel_tool_calls = Some(false);
            }
            let model = request.model.rsplit('/').next().unwrap_or_default();
            let no_upstream_stop = upstream_name == "openai-responses"
                || (request.stop.len() > 4
                    && matches!(
                        upstream_name.as_str(),
                        "openai" | "gemini" | "gemini-interactions"
                    ))
                || (upstream_name == "openai"
                    && (model == "o3"
                        || model.starts_with("o3-")
                        || model == "o4-mini"
                        || model.starts_with("o4-mini-")
                        || ["gpt-6-luna", "gpt-6.3-astra"].iter().any(|family| {
                            model == *family
                                || model
                                    .strip_prefix(family)
                                    .is_some_and(|s| s.starts_with('-'))
                        })));
            let stop = if no_upstream_stop {
                std::mem::take(&mut request.stop)
            } else {
                Vec::new()
            };
            let validate_json = upstream_name == "anthropic"
                && matches!(
                    request.output_format,
                    Some(crate::protocol::OutputFormat::JsonObject)
                );
            Ok::<_, Error>((
                replay,
                stop,
                response_compat::Options {
                    context,
                    legacy_chat,
                    serial_tools,
                    validate_json,
                },
            ))
        };
        let (metadata, mut chain) = if let Some(mut canonical) = routing_canonical.take() {
            let metadata = crate::protocol::RequestMetadata {
                model: canonical.model.clone(),
                stream: canonical.stream,
                include_usage: canonical.include_usage,
            };
            canonical.stream = route.config.stream.unwrap_or(metadata.stream);
            canonical.include_usage |= force_upstream_usage;
            if let Some(model) = &route.config.upstream_model {
                canonical.model = model.clone();
            }
            (replay_scope, local_stop, compat) = prepare(replay.as_ref(), &mut canonical)?;
            let output = if route.upstream.asynchronous() {
                route.upstream.encode_request_async(&canonical).await?
            } else {
                route.upstream.encode_request(&canonical)?
            };
            let chain = Bytes::from(crate::json::to_vec(&output)?).into();
            drop(lease);
            (metadata, chain)
        } else if !convert && !request_filters && route.client.builtin_protocol().is_some() {
            let body = lease.freeze();
            let native = native_identity;
            if native.is_some() && route.config.upstream_model.is_some() {
                return Err(Error::Invalid(
                    "native agent requests cannot use an upstream_model alias".into(),
                ));
            }
            let path_model = native
                .as_ref()
                .or(route.path_metadata.as_ref())
                .map(|meta| meta.model.as_str());
            let raw = if let Some(scan) = routing_scan.take() {
                scan
            } else {
                crate::json::raw::scan(body.bytes(), path_model)?
            };
            let chain = crate::json::raw::rewrite_cached_with_usage(
                body.bytes().clone(),
                &raw,
                if model_in_path {
                    None
                } else {
                    peer_alias
                        .as_ref()
                        .map(|alias| (alias.remote_id.as_ref(), &alias.json))
                        .or_else(|| {
                            route
                                .config
                                .upstream_model
                                .as_deref()
                                .zip(route.model_json.as_ref())
                        })
                },
                if model_in_path {
                    None
                } else {
                    route.config.stream
                },
                force_upstream_usage && route.config.stream.unwrap_or(raw.stream),
                c.max_request_bytes,
            )?;
            let metadata = crate::protocol::RequestMetadata {
                model: raw.model.into_owned(),
                stream: if model_in_path {
                    route.path_metadata.as_ref().expect("path metadata").stream
                } else {
                    raw.stream
                },
                include_usage: raw.include_usage,
            };
            request_owner = Some(body);
            (metadata, chain)
        } else if convert && !request_filters {
            if lease.data_mut().len() >= c.json_offload_threshold_bytes
                && route.client.builtin_protocol().is_some()
                && route.upstream.builtin_protocol().is_some()
                && !route.client.asynchronous()
                && !route.upstream.asynchronous()
            {
                let job = self
                    .resources
                    .json_jobs
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| Error::Busy)?;
                let client = route.client.clone();
                let upstream = route.upstream.clone();
                let config = route.config.clone();
                let policy = route.request_fields.clone();
                let activity = self
                    .resources
                    .tasks
                    .enter(crate::integrations::tasks::Kind::Json);
                let replay_for_job = replay.clone();
                let (metadata, chain, budget, scope, stop, options) =
                    tokio::task::spawn_blocking(move || {
                        let _activity = activity;
                        let _job = job;
                        let (metadata, mut canonical, forwarded, conversion) =
                            decode_conversion_request(
                                client.as_ref(),
                                lease.data_mut(),
                                &config.path,
                                model_in_path,
                                policy.as_deref(),
                                compatible.then_some(upstream.name()),
                            )?;
                        canonical.stream = config.stream.unwrap_or(metadata.stream);
                        canonical.include_usage |= force_upstream_usage;
                        if let Some(model) = config.upstream_model {
                            canonical.model = model;
                        }
                        let (scope, stop, options) =
                            prepare(replay_for_job.as_ref(), &mut canonical)?;
                        let output = finish_conversion(
                            conversion,
                            upstream.encode_request(&canonical)?,
                            forwarded,
                            shared_credentials,
                        )?;
                        let output = Bytes::from(crate::json::to_vec(&output)?);
                        drop(lease);
                        drop(canonical);
                        request_budget.resize(output.len())?;
                        Ok::<_, Error>((
                            metadata,
                            crate::buffer::BufferChain::from(output),
                            request_budget,
                            scope,
                            stop,
                            options,
                        ))
                    })
                    .await
                    .map_err(|_| Error::Protocol("request conversion task failed".into()))??;
                request_budget = budget;
                local_stop = stop;
                replay_scope = scope;
                compat = options;
                (metadata, chain)
            } else {
                let (metadata, mut canonical, forwarded, conversion) =
                    if route.client.asynchronous() {
                        let (metadata, canonical) = route
                            .client
                            .decode_request_buffer_async(lease.data_mut(), &route.config.path)
                            .await?;
                        (metadata, canonical, None, Conversion::default())
                    } else {
                        decode_conversion_request(
                            route.client.as_ref(),
                            lease.data_mut(),
                            &route.config.path,
                            model_in_path,
                            route.request_fields.as_deref(),
                            compatible.then_some(route.upstream.name()),
                        )?
                    };
                canonical.stream = route.config.stream.unwrap_or(metadata.stream);
                canonical.include_usage |= force_upstream_usage;
                if let Some(model) = &route.config.upstream_model {
                    canonical.model = model.clone();
                }
                (replay_scope, local_stop, compat) = prepare(replay.as_ref(), &mut canonical)?;
                let output = if route.upstream.asynchronous() {
                    route.upstream.encode_request_async(&canonical).await?
                } else {
                    route.upstream.encode_request(&canonical)?
                };
                let output = finish_conversion(conversion, output, forwarded, shared_credentials)?;
                let mut chain = crate::buffer::BufferChain::default();
                chain.push(Bytes::from(crate::json::to_vec(&output)?));
                drop(lease);
                (metadata, chain)
            }
        } else {
            let mut conversion = Conversion::default();
            let mut input = filtered_input.take().expect("filtered request JSON");
            let forwarded = route
                .request_fields
                .as_ref()
                .map(|policy| policy.extract(&mut input))
                .transpose()?;
            let mut decoded = if route.client.asynchronous() {
                Some(route.client.decode_request_async(input.clone()).await?)
            } else {
                None
            };
            let metadata = if let Some(request) = &decoded {
                crate::protocol::RequestMetadata {
                    model: request.model.clone(),
                    stream: request.stream,
                    include_usage: request.include_usage,
                }
            } else {
                route.client.request_metadata(&input, &route.config.path)?
            };
            let stream = route.config.stream.unwrap_or(metadata.stream);
            let output = if convert {
                if model_in_path {
                    input["model"] = json!(metadata.model);
                    input["stream"] = json!(stream);
                }
                let mut canonical = if let Some(request) = decoded.take() {
                    request
                } else {
                    conversion = Conversion::prepare(
                        route.client.name(),
                        compatible.then_some(route.upstream.name()),
                        &mut input,
                    )?;
                    route.client.decode_request(input)?
                };
                canonical.stream = stream;
                canonical.include_usage |= force_upstream_usage;
                if let Some(model) = &route.config.upstream_model {
                    canonical.model = model.clone();
                }
                (replay_scope, local_stop, compat) = prepare(replay.as_ref(), &mut canonical)?;
                if route.upstream.asynchronous() {
                    route.upstream.encode_request_async(&canonical).await?
                } else {
                    route.upstream.encode_request(&canonical)?
                }
            } else {
                if force_upstream_usage && stream {
                    if input
                        .get("stream_options")
                        .is_some_and(|v| !v.is_object() && !v.is_null())
                    {
                        return Err(Error::Invalid("stream_options must be object".into()));
                    }
                    input["stream_options"]["include_usage"] = json!(true);
                }
                if !model_in_path {
                    if let Some(model) = peer_alias
                        .as_ref()
                        .map(|alias| alias.remote_id.as_ref())
                        .or(route.config.upstream_model.as_deref())
                    {
                        input["model"] = json!(model);
                    }
                    if route.config.stream.is_some() {
                        input["stream"] = json!(stream);
                    }
                }
                input
            };
            let output = finish_conversion(conversion, output, forwarded, shared_credentials)?;
            let mut chain = crate::buffer::BufferChain::default();
            chain.push(Bytes::from(crate::json::to_vec(&output)?));
            drop(lease);
            (metadata, chain)
        };
        life.ctx.state.advance(Phase::Routing)?;
        let model = metadata.model;
        let stream = route.config.stream.unwrap_or(metadata.stream);
        let include_usage = metadata.include_usage;
        let check_candidates = (stream
            && !convert
            && route.peer_provider.as_ref().is_some_and(|p| p.is_reverse())
            && route.upstream.name() == "openai"
            && !life.strict_metering()
            && !life.byok_active
            && !life
                .filters
                .iter()
                .any(|f| f.needs_billing() || f.needs_sse_events()))
        .then(|| chat_integrity::candidates(&chain));
        #[cfg(feature = "otel")]
        let mut promoted_stream = if stream {
            let allow_terminal = check_candidates.is_none()
                && c.observability.otel.performance.stream_usage_terminal
                && !convert
                && !life.strict_metering()
                && !life.byok_active
                && life.filters.is_empty()
                && life.access.is_none();
            life.observation.as_mut().is_some_and(|o| {
                let eligible = allow_terminal
                    && o.usage_enabled
                    && o.owned
                        .as_ref()
                        .is_some_and(|owned| owned.supports_terminal_sse(c.max_event_bytes));
                !eligible && o.promote_owned()
            })
        } else {
            false
        };
        if model.is_empty() || model.len() > 256 {
            return Err(Error::Invalid("model must have 1..=256 bytes".into()));
        }
        life.ctx.client_model = model.clone();
        if life.byok_active
            && let Some(o) = &mut life.observation
        {
            o.pricing = self.byok.as_ref().and_then(|b| {
                b.price(
                    route.upstream.name(),
                    route.effective_model.as_deref().unwrap_or(&model),
                    &route.urls[0],
                )
            });
        }
        if let Some(o) = &mut life.observation {
            o.report.upstream_model = peer_alias
                .as_ref()
                .map(|alias| alias.remote_id.clone())
                .or_else(|| route.effective_model.clone());
            o.report.metering_model = route
                .metering_model
                .clone()
                .or_else(|| peer_alias.as_ref().map(|_| Arc::from(model.as_str())))
                .or_else(|| o.report.upstream_model.clone());
            if o.exports_reports() {
                if o.report.client_model.is_none() {
                    o.report.client_model = Some(report_client_model(
                        &model,
                        o.report.upstream_model.as_ref(),
                        o.report.metering_model.as_ref(),
                    ));
                }
                if o.report.upstream_model.is_none() {
                    o.report.upstream_model = o.report.client_model.clone();
                }
                if o.report.metering_model.is_none() {
                    o.report.metering_model = o.report.upstream_model.clone();
                }
            }
        }
        let exchange = client_head.as_ref().map(|(uri, headers)| {
            http_policy::Exchange::new(route, &route.config.client_protocol, uri, headers)
        });
        let mut http = exchange
            .as_ref()
            .map(|exchange| exchange.request(&route.urls[usize::from(stream)]))
            .transpose()?
            .unwrap_or_default();
        if let Some(exchange) = &exchange {
            let id = life.deployment.as_ref().map(|d| d.id());
            let target = id
                .as_deref()
                .map(|id| (id, route.urls[usize::from(stream)].as_str()));
            exchange.prepare(&mut http, &mut chain, target).await?;
        }
        // The prepared bytes are checked once, before metering and dispatch.
        // A permitted retry reuses exactly those bytes and the same decision.
        if life.filters.iter().any(|f| f.needs_upstream_json()) {
            if chain.byte_len() > c.max_request_bytes {
                return Err(Error::Limit("upstream request bytes"));
            }
            let input = serde_json::from_reader(bytes::Buf::reader(chain))?;
            chain = plugin::filter_upstream_json(&mut life.filters, &mut life.ctx, input)
                .await?
                .into();
        }
        let output_len = chain.byte_len();
        if output_len > c.max_request_bytes {
            return Err(Error::Limit("upstream request bytes"));
        }
        #[cfg(feature = "protocol-anthropic")]
        if route.upstream.name() == "anthropic" {
            http.validate_claude(&chain, route.effective_model.as_deref().unwrap_or(&model))?;
        }
        request_budget.resize(output_len)?;
        if let Some(d) = &mut life.deployment {
            d.reserve_tokens(
                &chain,
                route.upstream.as_ref(),
                route.effective_model.as_deref().unwrap_or(&model),
                stream,
            )?;
        }
        if let Some(access) = &mut life.access {
            access.bind_runtime_channel(route.portal_channel.clone());
            if !life.byok_active {
                let input = self
                    .verified_input(
                        &chain,
                        route.effective_model.as_deref().unwrap_or(&model),
                        route.upstream.name(),
                    )
                    .await?;
                match access {
                    RequestTicket::Local(t) => t.verified_input = input,
                    RequestTicket::Portal(t) => {
                        t.configure_funding(input, stream.then_some(&route.urls[1]))
                    }
                }
                access.bind_supplier(
                    &route.config.upstream_url,
                    route.effective_model.as_deref().unwrap_or(&model),
                );
            }
            access
                .admit_with_adapter(
                    &chain,
                    route.effective_model.as_deref().unwrap_or(&model),
                    route.metering_model.as_deref(),
                    route.upstream.as_ref(),
                    &route.config.client_protocol,
                    stream,
                    life.byok_active,
                )
                .await?;
        }
        life.ctx.state.advance(Phase::Connecting)?;
        if route.peer_provider.is_none()
            && let Some(access) = &mut life.access
        {
            access.dispatched();
        }
        let protocol = &route.config.upstream_protocol;
        let target_url = &route.urls[usize::from(stream)];
        let federation_forward = imported
            || peer_group
            || matches!(
                target_url.path(),
                crate::config::federation::INFERENCE
                    | crate::config::federation::RESPONSES_INFERENCE
            );
        let max_retries = if federation_forward {
            0
        } else {
            c.inference_retry
                .retry_limit(protocol, self.routing.retry_override(index, &model))
        };
        let max_retries = life
            .schedule
            .as_ref()
            .map_or(max_retries, |s| max_retries.min((s.max_attempts - 1) as u8));
        let (response, winning_route) = match self
            .dispatch_inference(
                inference_retry::Dispatch {
                    peer_permit,
                    route,
                    exchange: exchange.as_ref(),
                    client_headers: client_head.as_ref().map(|(_, headers)| headers),
                    model: &model,
                    stream,
                    chain,
                    request_owner,
                    request_budget,
                    http,
                    max_retries,
                    routing: has_routing.then_some(inference_retry::SelectedRoute {
                        entry: index,
                        target: selected,
                        output_cap: retry_output_cap,
                    }),
                },
                life,
            )
            .await?
        {
            inference_retry::Outcome::Accepted(response, target) => (response, target),
            inference_retry::Outcome::Rejected(response) => return Ok(response),
        };
        let route = winning_route.map_or(route, |i| &self.routes[i]);
        if let Some(o) = &mut life.observation
            && !route.peer_provider.as_ref().is_some_and(|p| p.is_reverse())
            && (!stream || route.urls[0].origin() == route.urls[1].origin())
        {
            o.bind_billing(route.billing.as_ref());
        }
        let http_response = exchange
            .as_ref()
            .map(|exchange| exchange.response(response.status(), response.headers()))
            .unwrap_or_default();
        #[cfg(feature = "otel")]
        let mut response = response;
        life.ctx.state.advance(Phase::Headers)?;
        if response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
        {
            return Err(Error::Protocol(
                "compressed upstream body despite identity negotiation".into(),
            ));
        }
        if stream {
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
            {
                return Err(Error::Protocol("expected text/event-stream".into()));
            }
            life.ctx.state.advance(Phase::Streaming)?;
            // Funded streams already force upstream usage for metering; that
            // usage is delivered to the client by default instead of stripped,
            // so same-protocol funded streams stay raw byte passthrough.
            let emit_usage = include_usage || life.strict_metering() || life.byok_active;
            let codecs = if convert {
                let mut upstream = route.upstream.stream_decoder(c.max_event_bytes);
                if compatible_response {
                    upstream =
                        crate::protocol::compatibility::decoder(upstream, route.upstream.name());
                }
                if let Some((session, scope)) = replay.zip(replay_scope) {
                    upstream = Box::new(gemini_history::Decoder {
                        upstream,
                        session,
                        scope,
                    });
                }
                let decoder: Box<dyn StreamDecoder> = if local_stop.is_empty() {
                    upstream
                } else {
                    Box::new(stop_sequences::Decoder {
                        upstream,
                        stop: stop_sequences::StopSequences::new(local_stop),
                    })
                };
                let decoder = if compat.serial_tools || compat.validate_json {
                    Box::new(response_compat::Decoder::new(
                        decoder,
                        compat.clone(),
                        c.max_event_bytes,
                    )) as Box<dyn StreamDecoder>
                } else {
                    decoder
                };
                let mut encoder = route.client.stream_encoder_at(
                    &model,
                    emit_usage,
                    c.max_event_bytes,
                    crate::integrations::epoch_seconds(),
                );
                encoder.set_response_context(compat.context.clone());
                let encoder = if compat.legacy_chat {
                    Box::new(response_compat::LegacyEncoder(encoder)) as Box<dyn StreamEncoder>
                } else {
                    encoder
                };
                let encoder = if compatible && route.client.name() == "openai-responses" {
                    Box::new(crate::protocol::compatibility::ResponsesEncoder(
                        encoder,
                        route.upstream.name().into(),
                    )) as Box<dyn StreamEncoder>
                } else {
                    encoder
                };
                Some((decoder, encoder))
            } else {
                None
            };
            #[cfg(feature = "otel")]
            if let Some(o) = &mut life.observation
                && (o.report.billing_preview.is_some()
                    || o.owned.as_ref().is_some_and(|owned| {
                        owned
                            .eligible_sse_length(response.content_length(), c.max_event_bytes)
                            .is_none()
                    }))
                && o.promote_owned()
            {
                promoted_stream = true;
                response = response.with_observation(o.otel.as_ref().and_then(|r| r.current()));
            }
            #[cfg(feature = "otel")]
            let downstream = if promoted_stream {
                life.observation.as_ref().and_then(|o| o.otel.clone())
            } else {
                None
            };
            let life = slot.take().expect("request lifecycle");
            #[cfg(feature = "otel")]
            let owned_fixed = life
                .observation
                .as_ref()
                .and_then(|o| o.owned.as_ref())
                .and_then(|o| o.eligible_sse_length(response.content_length(), c.max_event_bytes));
            #[cfg(feature = "otel")]
            let stream_body = if let Some(len) = owned_fixed {
                debug_assert!(
                    codecs.is_none()
                        && life.filters.is_empty()
                        && life.access.is_none()
                        && !life.strict_metering()
                        && !life.byok_active
                );
                self.fixed_owned_sse_body(response, life, route.upstream.clone(), len)
            } else {
                self.clone().stream_body(
                    response,
                    life,
                    codecs,
                    route.config.upstream_protocol.clone(),
                    route.client.clone(),
                    check_candidates,
                )
            };
            #[cfg(not(feature = "otel"))]
            let stream_body = self.clone().stream_body(
                response,
                life,
                codecs,
                route.config.upstream_protocol.clone(),
                route.client.clone(),
                check_candidates,
            );
            #[cfg(feature = "otel")]
            let stream_body = if let Some(request) = downstream {
                crate::telemetry::otel::observe_body(stream_body, request)
            } else {
                stream_body
            };
            Ok(http_response.apply(
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                    .header(header::CACHE_CONTROL, "no-cache, no-transform")
                    .header("x-accel-buffering", "no")
                    .header("x-request-id", crate::logging::request_id_header(id))
                    .body(stream_body)
                    .expect("static headers"),
            ))
        } else {
            #[cfg(feature = "otel")]
            if response.content_length().is_none()
                && let Some(o) = &mut life.observation
                && o.promote_owned()
            {
                response = response.with_observation(o.otel.as_ref().and_then(|r| r.current()));
            }
            if response
                .content_length()
                .is_some_and(|n| n > c.max_response_bytes as u64)
            {
                return Err(Error::UpstreamLimit("upstream response bytes"));
            }
            #[cfg(feature = "otel")]
            let deferred_usage = !convert
                && !life.strict_metering()
                && !life.byok_active
                && !life
                    .filters
                    .iter()
                    .any(|f| f.needs_response_json() || f.needs_billing())
                && response.content_length().is_some()
                && life.observation.as_mut().is_some_and(|o| {
                    if !o.usage_enabled || o.report.billing_preview.is_some() {
                        return false;
                    }
                    if let Some(owned) = &mut o.owned {
                        return owned.defer_usage(
                            route.upstream.clone(),
                            c.max_response_bytes,
                            response.content_length().unwrap_or(0) as usize,
                        );
                    }
                    o.otel.as_ref().is_some_and(|otel| {
                        otel.defer_usage(
                            route.upstream.clone(),
                            false,
                            c.max_response_bytes,
                            response.content_length().unwrap_or(0) as usize,
                        )
                    })
                });
            #[cfg(not(feature = "otel"))]
            let deferred_usage = false;
            if !convert
                && (!life.wants_usage() || deferred_usage)
                && !life
                    .filters
                    .iter()
                    .any(|f| f.needs_response_json() || f.needs_billing())
            {
                life.ctx.state.advance(Phase::Streaming)?;
                let length = response.content_length();
                let life = slot.take().expect("request lifecycle");
                let mut builder = Response::builder()
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-request-id", crate::logging::request_id_header(id));
                let body = if let Some(length) = length {
                    builder = builder.header(header::CONTENT_LENGTH, length);
                    let tunnel_end_timeout = route
                        .peer_provider
                        .as_ref()
                        .filter(|peer| peer.is_reverse())
                        .map(|_| Duration::from_secs(c.body_timeout_secs));
                    body::raw_json(response, life, length, None, tunnel_end_timeout).await?
                } else {
                    body::raw_unknown_length(response, life, c.max_response_bytes, None, None)
                };
                return Ok(http_response.apply(builder.body(body).expect("static headers")));
            }
            let mut upstream = response.bytes_stream();
            let mut lease = self.pool.checkout();
            while let Some(chunk) = upstream.next().await {
                let chunk = chunk.map_err(Error::http)?;
                if lease.data_mut().len().saturating_add(chunk.len()) > c.max_response_bytes {
                    return Err(Error::UpstreamLimit("upstream response bytes"));
                }
                if let Some(o) = &mut life.observation {
                    o.chunk(chunk.len(), false);
                }
                life._body_budget
                    .resize(lease.data_mut().len() + chunk.len())?;
                lease.data_mut().extend_from_slice(&chunk);
            }
            // When converting, reuse one parsed provider object for canonical decode + trusted usage.
            if compatible_response {
                crate::protocol::compatibility::provider_buffer(
                    route.upstream.name(),
                    lease.data_mut(),
                )?;
            }
            let mut metered_completion = None;
            let strict_metering = life.strict_metering();
            let meter_in_job = life.wants_usage()
                && convert
                && lease.data_mut().len() >= c.json_offload_threshold_bytes
                && !life
                    .filters
                    .iter()
                    .any(|f| f.needs_billing() || f.needs_response_json())
                && !route.upstream.asynchronous()
                && !route.client.asynchronous()
                && route.upstream.builtin_protocol().is_some()
                && route.client.builtin_protocol().is_some();
            if life.wants_usage() && !meter_in_job {
                let mut trusted = crate::billing::BillingRecord::default();
                if convert
                    && !route.upstream.asynchronous()
                    && !life.filters.iter().any(|f| f.needs_billing())
                {
                    metered_completion = Some(
                        (if strict_metering {
                            route
                                .upstream
                                .decode_response_metered_buffer(lease.data_mut(), &mut trusted)
                        } else {
                            route
                                .upstream
                                .decode_response_observed_buffer(lease.data_mut(), &mut trusted)
                        })
                        .map_err(|e| Error::Protocol(e.to_string()))?,
                    );
                } else {
                    if let Err(error) = route.upstream.observe_usage(&mut trusted, lease.data_mut())
                    {
                        if life.strict_metering() {
                            return Err(Error::Protocol(error.to_string()));
                        }
                        if let Some(o) = &mut life.observation {
                            o.report.error = Some("invalid_optional_usage");
                        }
                    }
                }
                life.observe_usage(&trusted, true)?;
            }
            if life.wants_usage() && !meter_in_job {
                life.upstream_complete = true;
            }
            if life.filters.iter().any(|f| f.needs_billing()) {
                let input = crate::billing::BillingInput {
                    protocol: &route.config.upstream_protocol,
                    source: "response",
                    data: lease.data_mut(),
                    event: None,
                };
                plugin::observe_billing(&mut life.filters, &mut life.ctx, input, c.max_event_bytes)
                    .await
                    .map_err(|e| Error::Protocol(e.to_string()))?;
            }
            let response_filters = life.filters.iter().any(|f| f.needs_response_json());
            let (output, owner) = if convert
                && metered_completion.is_none()
                && !response_filters
                && lease.data_mut().len() >= c.json_offload_threshold_bytes
                && route.upstream.builtin_protocol().is_some()
                && route.client.builtin_protocol().is_some()
                && !route.upstream.asynchronous()
                && !route.client.asynchronous()
            {
                let job = self
                    .resources
                    .json_jobs
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| Error::Busy)?;
                let upstream = route.upstream.clone();
                let client = route.client.clone();
                let mut budget =
                    std::mem::replace(&mut life._body_budget, self.resources.bodies.lease());
                let activity = self
                    .resources
                    .tasks
                    .enter(crate::integrations::tasks::Kind::Json);
                let (output, budget, trusted) = tokio::task::spawn_blocking(move || {
                    let _activity = activity;
                    let _job = job;
                    let mut trusted = crate::billing::BillingRecord::default();
                    let mut completion = if meter_in_job {
                        if strict_metering {
                            upstream.decode_response_metered_buffer(lease.data_mut(), &mut trusted)
                        } else {
                            upstream.decode_response_observed_buffer(lease.data_mut(), &mut trusted)
                        }
                    } else {
                        upstream.decode_response_buffer(lease.data_mut())
                    }
                    .map_err(|e| Error::Protocol(e.to_string()))?;
                    if let Some((session, scope)) = replay.zip(replay_scope) {
                        session.complete(scope, &mut completion)?;
                    }
                    if !local_stop.is_empty() {
                        stop_sequences::StopSequences::new(local_stop).complete(&mut completion);
                    }
                    compat.complete(&mut completion)?;
                    completion.model = model;
                    // Return a validated source meter even if client encoding or
                    // output-budget admission fails. Those are delivery failures.
                    let output = client
                        .encode_response_at(&completion, crate::integrations::epoch_seconds())
                        .map_err(|e| Error::Protocol(e.to_string()))
                        .and_then(|mut value| {
                            compat.context.apply(&mut value);
                            if compat.legacy_chat {
                                response_compat::legacy_chat(&mut value);
                            }
                            if compatible {
                                crate::protocol::compatibility::response(
                                    &mut value,
                                    upstream.name(),
                                );
                            }
                            crate::json::to_vec(&value).map(Bytes::from)
                        })
                        .and_then(|output| {
                            budget.resize(output.len())?;
                            Ok(output)
                        });
                    drop(lease);
                    drop(completion);
                    Ok::<_, Error>((
                        output,
                        budget,
                        if meter_in_job { Some(trusted) } else { None },
                    ))
                })
                .await
                .map_err(|_| Error::Protocol("response conversion task failed".into()))??;
                life._body_budget = budget;
                if let Some(trusted) = trusted {
                    life.observe_usage(&trusted, true)?;
                }
                life.upstream_complete = true;
                (output?, None)
            } else {
                let output = if convert || response_filters {
                    let mut value = if convert {
                        let mut completion = if let Some(completion) = metered_completion.take() {
                            Ok(completion)
                        } else if route.upstream.asynchronous() {
                            route
                                .upstream
                                .decode_response_buffer_async(lease.data_mut())
                                .await
                        } else {
                            route.upstream.decode_response_buffer(lease.data_mut())
                        }
                        .map_err(|e| Error::Protocol(e.to_string()))?;
                        life.upstream_complete = true;
                        if let Some((session, scope)) = replay.zip(replay_scope) {
                            session.complete(scope, &mut completion)?;
                        }
                        if !local_stop.is_empty() {
                            stop_sequences::StopSequences::new(local_stop)
                                .complete(&mut completion);
                        }
                        compat.complete(&mut completion)?;
                        completion.model = model;
                        let mut converted = if route.client.asynchronous() {
                            route.client.encode_response_async(&completion).await
                        } else {
                            route.client.encode_response_at(
                                &completion,
                                crate::integrations::epoch_seconds(),
                            )
                        }
                        .map_err(|e| Error::Protocol(e.to_string()))?;
                        compat.context.apply(&mut converted);
                        if compat.legacy_chat {
                            response_compat::legacy_chat(&mut converted);
                        }
                        if compatible {
                            crate::protocol::compatibility::response(
                                &mut converted,
                                route.upstream.name(),
                            );
                        }
                        converted
                    } else {
                        let value = crate::json::from_mut_slice(lease.data_mut())
                            .map_err(|_| Error::Protocol("invalid upstream JSON".into()))?;
                        life.upstream_complete = true;
                        value
                    };
                    for filter in &mut life.filters {
                        if filter.needs_response_json() {
                            if filter.asynchronous() {
                                filter.on_response_async(&mut life.ctx, &mut value).await?;
                            } else {
                                filter.on_response(&mut life.ctx, &mut value)?;
                            }
                        }
                    }
                    Some(Bytes::from(crate::json::to_vec(&value)?))
                } else {
                    life.upstream_complete = true;
                    None
                };
                response_bytes(lease, output)
            };
            if output.len() > c.max_response_bytes {
                return Err(Error::UpstreamLimit("response/plugin expansion"));
            }
            life.ctx.state.advance(Phase::Streaming)?;
            life._body_budget.resize(output.len())?;
            let output_len = output.len();
            life.finish_accounting().await?;
            let body = json_body(output, owner, slot.take().expect("request lifecycle"));
            Ok(http_response.apply(
                Response::builder()
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, output_len)
                    .header("x-request-id", crate::logging::request_id_header(id))
                    .body(body)
                    .expect("static response"),
            ))
        }
    }
    async fn send_inference(
        &self,
        target: InferenceTarget<'_>,
        chain: crate::buffer::BufferChain,
        stream: bool,
        observation: Option<&mut crate::telemetry::Observation>,
        correlation: Option<String>,
        access: Option<&mut RequestTicket>,
    ) -> Result<transport::UpstreamResponse> {
        let InferenceTarget {
            client_headers,
            peer_permit,
            deployment,
            route,
            credential,
            http,
            header_timeout,
        } = target;
        #[cfg(feature = "otel")]
        let mut observation = observation;
        let output_len = chain.byte_len();
        let output = if chain.len() == 1 {
            reqwest::Body::from(chain.into_iter().next().expect("one segment"))
        } else {
            reqwest::Body::wrap_stream(futures_util::stream::iter(
                chain.into_iter().map(Ok::<_, std::io::Error>),
            ))
        };
        let mut url = route.urls[usize::from(stream)].clone();
        http.apply_query(&mut url);
        if let Some(credential) = credential {
            credential.authorize(&url)?;
        }
        #[cfg(feature = "otel")]
        let call = observation.as_ref().and_then(|o| o.otel.as_ref()).map(|o| {
            o.begin(
                &http::Method::POST,
                &url,
                &route.config.upstream_protocol,
                stream,
                self.config.max_event_bytes,
            )
        });
        let trace = observation.as_ref().and_then(|o| o.report.trace);
        #[cfg(feature = "otel")]
        let trace = if let Some(owned) = observation.as_mut().and_then(|o| o.owned.as_mut()) {
            let identity = owned.begin(&http::Method::POST, &url, &route.config.upstream_protocol);
            if stream {
                owned.mark_stream();
            }
            identity.or(trace)
        } else {
            call.as_ref().and_then(|c| c.trace()).or(trace)
        };
        let (client, pool_lease) = self
            .http
            .select(&url, route.pools[usize::from(stream)].as_ref());
        let (route_headers, selected_key) = route.dispatch_headers(credential)?;
        // Reserve before propagation: four explicit headers, HTTP/1 Host and
        // one vacant slot. HeaderMap::entry reserves BEFORE looking up even an
        // existing Content-Length, so a completely full table still grows.
        // Keep normal reqwest execution, append order and credential sensitivity.
        let mut request = client.post(url).body(output).build().map_err(Error::http)?;
        let headers = request.headers_mut();
        headers.reserve(
            route_headers.len()
                + 6
                + usize::from(trace.is_some())
                + usize::from(correlation.is_some()),
        );
        let (length, trace_header) = if let Some(trace) = trace {
            let (length, parent) = trace.header_with_length(output_len as u64);
            (length, Some(parent))
        } else {
            (http::HeaderValue::from(output_len as u64), None)
        };
        headers.append(header::CONTENT_LENGTH, length);
        headers.append(
            header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        headers.append(
            header::ACCEPT_ENCODING,
            http::HeaderValue::from_static("identity"),
        );
        headers.append(
            header::ACCEPT,
            http::HeaderValue::from_static(if stream {
                "text/event-stream"
            } else {
                "application/json"
            }),
        );
        for (name, value) in route_headers.as_ref() {
            headers.append(name, value.clone());
        }
        http.apply_headers(headers);
        if let Some(parent) = trace_header {
            headers.append(http::header::HeaderName::from_static("traceparent"), parent);
        }
        if let Some(RequestTicket::Portal(t)) = access.as_deref() {
            t.credit_headers(headers)?;
        }
        let request = append_correlation(client, request, correlation)?;
        if let (Some(policy), Some(input)) = (&route.http_policy, client_headers) {
            if let Some(lease) = deployment.as_ref() {
                policy.upstream_deployment(&lease.id());
            }
            policy.upstream_headers(input, request.headers());
        }
        // Inference may spend an unbounded time computing before the first byte.
        // Preserve the reverse tunnel's dispatch notification and cancellation.
        let _ = header_timeout;
        let response = if let Some(peer) = &route.peer_provider {
            let permit =
                peer_permit.ok_or_else(|| Error::Config("missing peer reservation".into()))?;
            permit
                .send(peer, client, request, || {
                    if let Some(d) = deployment {
                        d.dispatched();
                    }
                    if let Some(access) = access {
                        access.dispatched();
                    }
                })
                .await?
        } else {
            client.execute(request).await.map_err(|error| {
                let error = error.without_url();
                tracing::debug!(error=?error, "upstream request transport failed");
                Error::http(error)
            })?
        };
        route.observe_credential(selected_key, response.status(), response.headers());
        #[cfg(feature = "otel")]
        if let Some(owned) = observation.as_mut().and_then(|o| o.owned.as_mut()) {
            owned.headers(response.status().as_u16());
        }
        let response = transport::UpstreamResponse::new(response, pool_lease);
        #[cfg(feature = "otel")]
        let response = response.with_observation(call);
        Ok(response)
    }
    /// An eligible transparent stream has no business decoding, metering,
    /// filtering or heartbeat output. Keep that machinery out of the boxed
    /// forwarding future. Only observation can promote on a fragmented read.
    #[cfg(feature = "otel")]
    fn fixed_owned_sse_body(
        &self,
        response: transport::UpstreamResponse,
        mut life: Lifecycle,
        adapter: Arc<dyn ProtocolAdapter>,
        len: usize,
    ) -> WireBody {
        let max_event = self.config.max_event_bytes;
        let wait_ms = self
            .config
            .observability
            .otel
            .performance
            .stream_credit_wait_ms;
        frames(async_stream::try_stream! {
            let mut upstream = response.bytes_stream();
            let mut shared: Option<(crate::telemetry::otel::RequestObservation, crate::telemetry::otel::Attempt, bool)> = None;
            loop {
                let next = upstream.next().await;
                let o = life.observation.as_mut().expect("owned stream observation");
                let chunk = match next {
                    Some(Ok(chunk)) => chunk,
                    Some(Err(_)) => {
                        life.ctx.state.advance(Phase::Failed)?;
                        Err::<Bytes, Error>(Error::Protocol("upstream stream read failed".into()))?
                    }
                    None => {
                        if let Some(owned) = &mut o.owned { owned.call_end(true, false); }
                        else if let Some((_, call, _)) = &shared {
                            call.end(true);
                        }
                        life.upstream_complete = true;
                        life.ctx.state.advance(Phase::Completed)?;
                        break;
                    }
                };
                let arrival = (!chunk.is_empty()).then(std::time::Instant::now);
                o.chunk(chunk.len(), false);
                if let Some(at) = arrival {
                    if let Some(owned) = &mut o.owned {
                        if owned.capture_sse(adapter.clone(), &chunk, len, at, max_event) {
                            yield Frame::data(chunk.into());
                            continue;
                        }
                        // Fragmentation or pressure: the existing bounded
                        // mailbox observes the original first frame too.
                        o.promote_owned();
                        let request = o.otel.as_ref().expect("promotion installs observation").clone();
                        let call = request.current().expect("promoted upstream call");
                        call.prefer_existing_decoder();
                        let admitted = request.defer_usage(adapter.clone(), true, max_event, 0);
                        debug_assert!(admitted, "the owned ticket transfers admission to its mailbox");
                        let ttft = request.delegate_transparent_delivery(adapter.name(), max_event);
                        shared = Some((request, call, ttft));
                    }
                    if let Some((request, call, ttft)) = &shared {
                        call.record_stream_arrival(at);
                        if let Some(wait) = request.stream_chunk(&chunk, Some(call), *ttft, wait_ms) {
                            Box::pin(wait.retry()).await;
                        }
                    }
                }
                yield Frame::data(chunk.into());
            }
        })
    }

    fn stream_body(
        self: Arc<Self>,
        response: transport::UpstreamResponse,
        mut life: Lifecycle,
        mut codecs: Option<(Box<dyn StreamDecoder>, Box<dyn StreamEncoder>)>,
        upstream_protocol: String,
        client: Arc<dyn ProtocolAdapter>,
        check_candidates: Option<usize>,
    ) -> WireBody {
        frames(async_stream::try_stream! {
            let mut integrity = check_candidates.map(|n| chat_integrity::Check::new(n, self.config.max_event_bytes));
            let version=response.version();
            let c=&self.config;
            #[cfg(feature="otel")]
            let terminal_len=life.observation.as_ref().and_then(|o|o.owned.as_ref()).and_then(|o|o.eligible_sse_length(response.content_length(),c.max_event_bytes));
            let mut upstream=response.bytes_stream();
            let windowed=matches!(life.access.as_ref(),Some(RequestTicket::Portal(t)) if t.windowed());
            let filter_sse=windowed||life.filters.iter().any(|f|f.needs_sse_events());
            let billing=life.filters.iter().any(|f|f.needs_billing());
            let funded=life.strict_metering()||life.byok_active;
            let observe_only=life.observation.as_ref().is_some_and(|o|o.usage_enabled)&&!funded;
            let reuse_usage=observe_only && codecs.as_mut().is_some_and(|(d,_)|d.enable_usage_observation());
            let usage_adapter=if observe_only && !reuse_usage{Some(self.registry.adapter(&upstream_protocol)?)}else{None};
            let mut observed_record=crate::billing::BillingRecord::default();
            let transform=codecs.is_some()||filter_sse;
            if life.observation.is_some() && let Some((decoder,_))=&mut codecs {decoder.enable_content_observation();}
            let mut meter_only=if funded&&codecs.is_none(){Some(self.registry.adapter(&upstream_protocol)?.stream_decoder(c.max_event_bytes))}else{None};
            if life.observation.is_some() && let Some(decoder)=&mut meter_only {decoder.enable_content_observation();}
            if funded {
                if let Some((decoder,_))=&mut codecs && !decoder.enable_billing(){
                    Err::<(),Error>(Error::Config("funded adapter lacks trusted metering".into()))?;
                }
                if let Some(decoder)=&mut meter_only && !decoder.enable_billing(){
                    Err::<(),Error>(Error::Config("funded adapter lacks trusted metering".into()))?;
                }
            }
            let mut discard=MeterOnlyEncoder;
            let parse=transform||billing||funded;
            #[cfg(feature="otel")]
            let mut otel_call=life.observation.as_ref().and_then(|o|o.otel.as_ref()).and_then(|o|o.current());
            #[cfg(feature="otel")]
            if (parse || observe_only) && let Some(call)=&otel_call {call.prefer_existing_decoder();}

            #[cfg(feature="otel")]
            // Deferred OTel reports retain aggregate counters only. Keep the
            // original provider details for a bound itemized price.
            let mut deferred_usage=if observe_only && !parse && life.observation.as_ref().is_none_or(|o|o.report.billing_preview.is_none()) {
                life.observation.as_ref().and_then(|o|o.otel.as_ref()).filter(|o|
                    o.defer_usage(usage_adapter.as_ref().expect("usage adapter").clone(),true,c.max_event_bytes,0)).cloned()
            } else { None };
            let mut analytics_active=observe_only;
            #[cfg(feature="otel")]
            if deferred_usage.is_some() {analytics_active=false;}
            #[cfg(feature="otel")]
            let mut transparent_ttft=deferred_usage.as_ref().is_some_and(|o|
                otel_call.is_some() && o.delegate_transparent_delivery(&upstream_protocol, c.max_event_bytes));
            let mut input_events=Vec::new();let mut pending=Vec::<sse::Event>::new();
            let mut sse=sse::Decoder::new(c.max_event_bytes);
            let mut heartbeat=Instant::now()+Duration::from_secs(c.heartbeat_secs);
            loop {
                let item = tokio::select! {
                    biased;
                    item = upstream.next() => item,
                    _ = tokio::time::sleep_until(heartbeat), if transform => {
                        yield Frame::data(Bytes::from_static(b": restai heartbeat\n\n").into());
                        heartbeat = Instant::now() + Duration::from_secs(c.heartbeat_secs);
                        continue;
                    }
                };
                let chunk=match item {
                    Some(Ok(chunk))=>chunk,
                    Some(Err(_))=>{life.ctx.state.advance(Phase::Failed)?;let error=Error::Protocol("upstream stream read failed".into());let packet=stream_error_for(&error,Some(client.as_ref()));if !transform{Err::<(),Error>(error)?;}yield Frame::data(packet.into());break;}
                    None=>{
                        if let Some(reason) = integrity.as_mut().and_then(|check| check.failure(life.ctx.id)) {
                            if let Some(o) = &mut life.observation { o.report.error = Some(reason); }
                            life.ctx.state.advance(Phase::Failed)?;
                            break;
                        }
                        #[cfg(feature="otel")]
                        if terminal_len.is_some() {
                            if let Some(o)=life.observation.as_mut().and_then(|o|o.owned.as_mut()) { o.call_end(true,false); }
                            else if let Some(call)=&otel_call { call.end(true); }
                        }
                        let finished=async {
                            if !parse{return Ok(Vec::new());}sse.finish()?;
                            let mut out=Vec::new();if let Some((decoder,encoder))=&mut codecs {
                                let was_complete=decoder.is_complete();
                                let result=crate::protocol::finish_stream(decoder.as_mut(),encoder.as_mut(),&mut out).await;
                                // A fused encoder can fail after the decoder accepted
                                // EOF/its final marker. Preserve only a NEW completion;
                                // an error on an already-ended decoder remains invalid.
                                if result.is_err()&&!was_complete&&decoder.is_complete(){
                                    if funded && let Some(record)=decoder.billing(){life.observe_usage(record,decoder.billing_complete())?;}
                                    life.upstream_complete=true;
                                }
                                result?;
                            }
                            if let Some(decoder)=&mut meter_only {decoder.finish()?;}
                            if funded {let record=codecs.as_ref().and_then(|(d,_)|d.billing()).or_else(||meter_only.as_ref().and_then(|d|d.billing()));if let Some(record)=record {let complete=codecs.as_ref().is_some_and(|(d,_)|d.billing_complete())||meter_only.as_ref().is_some_and(|d|d.billing_complete());life.observe_usage(record,complete)?;}}
                            life.upstream_complete=true;
                            plugin::finish_sse_async(&mut life.filters,&mut life.ctx,out,c.max_event_bytes).await
                        }.await;
                        match finished {
                            Ok(mut events)=>{life.finish_accounting().await?;for output in event_batches(&mut events){yield Frame::data(output?);}life.ctx.state.advance(Phase::Completed)?;}
                            Err(error)=>{life.ctx.state.advance(Phase::Failed)?;let packet=stream_error_for(&error,Some(client.as_ref()));if !transform {Err::<(),Error>(error)?;}yield Frame::data(packet.into());}
                        }
                        break;
                    }
                };
                #[cfg(feature="otel")]
                let terminal_arrival=(terminal_len.is_some() && !chunk.is_empty()).then(std::time::Instant::now);
                if let Some(o)=&mut life.observation {o.chunk(chunk.len(),false);}
                heartbeat=Instant::now()+Duration::from_secs(c.heartbeat_secs);
                if !parse {
                    if let Some(check) = &mut integrity {
                        for start in (0..chunk.len()).step_by(c.buffer_size) {
                            check.push(chunk.slice(start..chunk.len().min(start+c.buffer_size)));
                        }
                    }
                    #[cfg(feature="otel")]
                    if let Some(len)=terminal_len
                        && let Some(observation)=&mut life.observation
                    {
                        if let Some(at)=terminal_arrival {
                            if let Some(owned)=&mut observation.owned {
                                if owned.capture_sse(usage_adapter.as_ref().expect("terminal SSE adapter").clone(),&chunk,len,at,c.max_event_bytes) {
                                    yield Frame::data(chunk.into());continue;
                                }
                                // First nonempty frame was fragmented or could not
                                // retain credit. Materialize normal streaming state
                                // before handing off its first fact.
                                observation.promote_owned();
                                otel_call=observation.otel.as_ref().and_then(|o|o.current());
                                if let Some(call)=&otel_call {call.prefer_existing_decoder();}
                                deferred_usage=observation.otel.as_ref().filter(|o|o.defer_usage(usage_adapter.as_ref().expect("usage adapter").clone(),true,c.max_event_bytes,0)).cloned();
                                transparent_ttft=deferred_usage.as_ref().is_some_and(|o|otel_call.is_some()&&o.delegate_transparent_delivery(&upstream_protocol,c.max_event_bytes));
                                if deferred_usage.is_some() {analytics_active=false;}
                            }
                            if let Some(call)=&otel_call {call.record_stream_arrival(at);}
                        } else if observation.owned.is_some() {
                            yield Frame::data(chunk.into());continue;
                        }
                    }
                    #[cfg(feature="otel")]
                    if let Some(o)=&deferred_usage && let Some(wait)=o.stream_chunk(&chunk, otel_call.as_ref(), transparent_ttft, c.observability.otel.performance.stream_credit_wait_ms) {
                        // Do not poll more upstream while holding the current chunk.
                        // Forwarding continues even when optional telemetry times out.
                        // Keep timer/waker state out of ordinary response bodies.
                        Box::pin(wait.retry()).await;
                    }
                    if analytics_active && let Some(adapter)=&usage_adapter {
                        for start in (0..chunk.len()).step_by(c.buffer_size) {
                            let fragment=chunk.slice(start..chunk.len().min(start+c.buffer_size));
                            if sse.push_bytes_into(fragment,&mut input_events).is_err(){analytics_active=false;sse=sse::Decoder::new(c.max_event_bytes);input_events.clear();if let Some(o)=&mut life.observation{o.report.error=Some("invalid_optional_sse");}break;}
                            for event in input_events.drain(..){
                                #[cfg(feature = "otel")]
                                if let Some(call)=&otel_call {call.event(&event);}
                                match adapter.observe_stream_usage(&mut observed_record,&event){Ok(complete)=>life.observe_usage(&observed_record,complete)?,Err(_)=>{if let Some(o)=&mut life.observation{o.report.error=Some("invalid_optional_usage");}}}}
                        }
                    }
                    yield Frame::data(chunk.into());continue;
                }
                // Bound each parser batch even when an upstream coalesces many small events.
                for start in (0..chunk.len()).step_by(c.buffer_size){
                    let fragment=chunk.slice(start..chunk.len().min(start+c.buffer_size));
                    let transformed=async {
                        // A malformed frame/event following a terminal in the same
                        // chunk must still invalidate the source, not settle it.
                        life.upstream_complete=false;
                        sse.push_bytes_into(fragment,&mut input_events)?;
                        let mut pending_bytes = 0usize;
                        if !pending.is_empty() && codecs.as_ref().is_some_and(|(d,e)| d.asynchronous() || e.asynchronous()) {
                            for e in &pending { pending_bytes = pending_bytes.saturating_add(e.encoded_len()?); }
                        }
                        for event in input_events.drain(..){
                            life.upstream_complete=false;
                            if windowed && event.event.as_deref()==Some("restai.credit") {
                                if let Some(RequestTicket::Portal(t))=life.access.as_mut(){
                                    Box::pin(t.advance(&event.data)).await?;
                                }
                                continue;
                            }
                            if let Some(adapter)=&usage_adapter && let Ok(complete)=adapter.observe_stream_usage(&mut observed_record,&event) {life.observe_usage(&observed_record,complete)?;}
                            // Retain raw data only for subscribed hooks. Trusted source
                            // decoding/metering precedes fallible presentation hooks.
                            #[cfg(feature = "otel")]
                            if let Some(call)=&otel_call {call.event(&event);}
                            let billing_event=billing.then(||event.clone());
                            if let Some((decoder,encoder))=&mut codecs{
                                let was_complete=decoder.is_complete();
                                let result=crate::protocol::transcode_event_with_budget(decoder.as_mut(),encoder.as_mut(),event,&mut pending,&mut pending_bytes,c.max_event_bytes.saturating_mul(4)).await;
                                if reuse_usage && let Some((record, Ok(complete))) = decoder.take_usage_observation() {
                                    life.observe_usage(record,complete)?;
                                }
                                if result.is_err()&&!was_complete&&decoder.is_complete(){
                                    if funded && let Some(record)=decoder.billing(){life.observe_usage(record,decoder.billing_complete())?;}
                                    life.upstream_complete=true;
                                }
                                result?;
                            }
                            else if let Some(decoder)=&mut meter_only {
                                // meter_only bills from its own parse; SSE
                                // filters still need the raw event.
                                if filter_sse {
                                    decoder.transcode_into(event.clone(),&mut discard,&mut pending)?;
                                    pending.push(event);
                                } else {
                                    decoder.transcode_into(event,&mut discard,&mut pending)?;
                                }
                            }
                            else if filter_sse {pending.push(event);}
                            if let Some(o)=&mut life.observation && o.report.first_content_micros.is_none(){let content=codecs.as_ref().is_some_and(|(d,_)|d.has_content())||meter_only.as_ref().is_some_and(|d|d.has_content());if content{o.chunk(0,true);}}
                            if funded {let decoder=codecs.as_ref().map(|(d,_)|d.as_ref()).or_else(||meter_only.as_ref().map(|d|d.as_ref()));if let Some(decoder)=decoder && let Some(record)=decoder.billing() {life.observe_usage(record,decoder.billing_complete())?;}}
                            life.upstream_complete=codecs.as_ref().is_some_and(|(d,_)|d.is_complete())||meter_only.as_ref().is_some_and(|d|d.is_complete());
                            if let Some(event)=&billing_event {
                                let input=crate::billing::BillingInput {protocol:&upstream_protocol,source:"sse",data:&event.data,event:event.event.as_deref()};
                                plugin::observe_billing(&mut life.filters,&mut life.ctx,input,c.max_event_bytes).await?;
                            }
                        }
                        let max = c.max_event_bytes.saturating_mul(4);
                        let terminal = codecs.as_ref().is_some_and(|(d,_)| d.is_complete())
                            || meter_only.as_ref().is_some_and(|d| d.is_complete());
                        if filter_sse {
                            // A completed decoder is recycled without another EOF poll.
                            // Keep the last batch unfiltered until the whole chunk has
                            // been checked, so a split trailer cannot drain it twice.
                            if terminal && start + c.buffer_size < chunk.len() {
                                plugin::validate_events(&pending, max)?;
                                return Ok(false);
                            }
                            let events = std::mem::take(&mut pending);
                            pending = if terminal {
                                if let Err(error) = sse.finish() {
                                    life.upstream_complete = false;
                                    return Err(error);
                                }
                                life.upstream_complete = true;
                                plugin::finish_sse_async(&mut life.filters, &mut life.ctx, events, max).await?
                            } else {
                                plugin::filter_events_async(&mut life.filters, &mut life.ctx, events, max).await?
                            };
                        } else {
                            plugin::validate_events(&pending, max)?;
                        }
                        Ok::<bool,Error>(!(life.durable() && terminal))
                    }.await;
                    match transformed{
                        Ok(true) => for output in event_batches(&mut pending) { yield Frame::data(output?); },
                        Ok(false) => {}
                        Err(error)=>{life.ctx.state.advance(Phase::Failed)?;let packet=stream_error_for(&error,Some(client.as_ref()));if !transform {Err::<(),Error>(error)?;}yield Frame::data(packet.into());return;}
                    }
                }
                let terminal=codecs.as_ref().is_some_and(|(d,_)|d.is_complete())||meter_only.as_ref().is_some_and(|d|d.is_complete());
                if terminal {
                    #[cfg(feature = "otel")]
                    if let Some(call)=life.observation.as_ref().and_then(|o|o.otel.as_ref()).and_then(|o|o.current()){call.end(true);}
                    if life.durable() && !filter_sse && let Err(error)=sse.finish() {life.ctx.state.advance(Phase::Failed)?;life.upstream_complete=false;Err::<(),Error>(error)?;}
                    life.upstream_complete=true;
                    life.finish_accounting().await?;
                }
                for output in event_batches(&mut pending) { yield Frame::data(output?); }
                if !transform {yield Frame::data(chunk.into());}
                if terminal {
                    life.ctx.state.advance(Phase::Completed)?;
                    upstream::recycle(&self.resources, upstream, version,
                        c.upstream_drain_timeout_ms, c.upstream_drain_max_bytes);
                    break;
                }
            }
        })
    }
}
struct MeterOnlyEncoder;
impl StreamEncoder for MeterOnlyEncoder {
    fn encode(&mut self, _: crate::protocol::Delta) -> Result<Vec<crate::sse::Event>> {
        Ok(Vec::new())
    }
    fn encode_text_into(&mut self, _: &str, _: &mut Vec<crate::sse::Event>) -> Result<()> {
        Ok(())
    }
    fn encode_arguments_into(
        &mut self,
        _: usize,
        _: &str,
        _: &mut Vec<crate::sse::Event>,
    ) -> Result<()> {
        Ok(())
    }
}
fn stream_error(error: &Error) -> Bytes {
    stream_error_for(error, None)
}
fn stream_error_for(error: &Error, adapter: Option<&dyn ProtocolAdapter>) -> Bytes {
    let message = match error {
        Error::Timeout(m) => format!("timeout: {m}"),
        Error::Upstream { message, .. } => message.clone(),
        Error::Limit(m) => format!("limit exceeded: {m}"),
        _ => "upstream stream failed or ended prematurely".into(),
    };
    let body = adapter.map_or_else(
        || json!({"type":"error","error":{"type":"gateway_error","message":message}}),
        |adapter| adapter.stream_error_body(&message),
    );
    let event = if body.get("type").and_then(serde_json::Value::as_str) == Some("response.failed") {
        "response.failed"
    } else {
        "error"
    };
    Bytes::from(format!(
        "event: {event}\ndata: {}\n\n",
        crate::json::to_string(&body).expect("serializable stream error")
    ))
}
// Reuse an immutable name only when it is the actual client model, not an
// upstream alias. Dynamic names keep the existing bounded owned fallback.
fn report_client_model(
    model: &str,
    upstream: Option<&Arc<str>>,
    metering: Option<&Arc<str>>,
) -> Arc<str> {
    upstream
        .filter(|value| value.as_ref() == model)
        .or_else(|| metering.filter(|value| value.as_ref() == model))
        .cloned()
        .unwrap_or_else(|| Arc::from(model))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

#[cfg(test)]
mod response_tests {
    use super::*;

    #[cfg(feature = "protocol-openai")]
    #[tokio::test]
    async fn upstream_key_env_and_api_key_override_are_independent() {
        use crate::config::secrets::{MapSecrets, ResolvedSecrets};

        let config = crate::GatewayConfig::from_toml(
            r#"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "https://provider.example/v1/chat/completions"
upstream_model = "fixed"
api_key_env = "ORIGINAL"

[upstream_key_env]
"https://provider.example/v1/chat/completions#fixed" = "NESTED"

[upstream_api_key_env]
"https://provider.example/v1/chat/completions#fixed" = "OVERRIDE"
"https://other.example/v1/chat/completions#fixed" = "UNUSED"
"#,
        )
        .unwrap()
        .legacy(&crate::AuthPolicy::HostManaged);
        let provider = MapSecrets(
            [
                ("OVERRIDE".into(), "override-test-value".into()),
                ("NESTED".into(), "nested-test-value".into()),
            ]
            .into_iter()
            .collect(),
        );
        let secrets = ResolvedSecrets::load(&config, &provider).await.unwrap();
        let resources = crate::integrations::native::resources(&config);
        let gateway =
            PreparedGateway::prepare(config, Registry::builtins(), resources, None, &secrets)
                .unwrap();
        let headers = &gateway.routes[0].headers;
        assert_eq!(headers[header::AUTHORIZATION], "Bearer override-test-value");
        assert_eq!(headers["x-restai-upstream-key"], "nested-test-value");
        assert!(headers["x-restai-upstream-key"].is_sensitive());
    }
    #[test]
    fn report_client_model_reuses_only_exact_names_without_allocating() {
        let upstream: Arc<str> = "model-a".into();
        let metering: Arc<str> = "model-b".into();
        let measured = allocation_counter::measure(|| {
            for _ in 0..1000 {
                assert!(Arc::ptr_eq(
                    &report_client_model("model-a", Some(&upstream), Some(&metering)),
                    &upstream,
                ));
                assert!(Arc::ptr_eq(
                    &report_client_model("model-b", Some(&upstream), Some(&metering)),
                    &metering,
                ));
            }
        });
        assert_eq!(measured.count_total, 0);
        let dynamic = report_client_model("client-alias", Some(&upstream), Some(&metering));
        assert_eq!(dynamic.as_ref(), "client-alias");
        assert!(!Arc::ptr_eq(&dynamic, &upstream));
        assert!(!Arc::ptr_eq(&dynamic, &metering));
        assert_eq!(
            report_client_model("dynamic", None, None).as_ref(),
            "dynamic"
        );
    }

    #[test]
    fn correlation_keeps_duplicate_order_and_sensitive_headers() {
        let client = reqwest::Client::new();
        let mut auth = http::HeaderValue::from_static("Bearer private-test-key");
        auth.set_sensitive(true);
        let request = client
            .post("http://127.0.0.1/")
            .header("x-client-request-id", "route-value")
            .header(header::AUTHORIZATION, auth)
            .header("traceparent", "original-trace")
            .build()
            .unwrap();
        let request = append_correlation(&client, request, Some("request-value".into())).unwrap();
        let ids: Vec<_> = request
            .headers()
            .get_all("x-client-request-id")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(ids, ["route-value", "request-value"]);
        assert!(request.headers()[header::AUTHORIZATION].is_sensitive());
        assert_eq!(request.headers()["traceparent"], "original-trace");
    }
    #[test]
    fn reserved_upstream_headers_survive_clone_host_and_occupied_entry_without_rehash() {
        for authenticated in [false, true] {
            for trace in [false, true] {
                for correlation in [false, true] {
                    let mut headers = http::HeaderMap::new();
                    let route_headers = usize::from(authenticated);
                    headers
                        .reserve(route_headers + 6 + usize::from(trace) + usize::from(correlation));
                    for name in [
                        "content-length",
                        "content-type",
                        "accept-encoding",
                        "accept",
                    ] {
                        headers.append(
                            http::header::HeaderName::from_static(name),
                            http::HeaderValue::from_static("value"),
                        );
                    }
                    if authenticated {
                        headers.append(
                            header::AUTHORIZATION,
                            http::HeaderValue::from_static("value"),
                        );
                    }
                    if trace {
                        headers.append("traceparent", http::HeaderValue::from_static("value"));
                    }
                    if correlation {
                        headers.append(
                            "x-client-request-id",
                            http::HeaderValue::from_static("value"),
                        );
                    }
                    let before = headers.capacity();
                    let default_lookup = allocation_counter::measure(|| {
                        headers
                            .entry(header::ACCEPT)
                            .or_insert(http::HeaderValue::from_static("*/*"));
                    });
                    assert_eq!(default_lookup.count_total, 0);
                    assert_eq!(headers.capacity(), before);
                    // reqwest clones the map; Vec::clone compacts the entries.
                    let mut wire = headers.clone();
                    wire.entry(header::HOST)
                        .or_insert(http::HeaderValue::from_static("example.test"));
                    let before = wire.capacity();
                    let existing_lookup = allocation_counter::measure(|| {
                        wire.entry(header::CONTENT_LENGTH)
                            .or_insert(http::HeaderValue::from_static("0"));
                    });
                    assert_eq!(
                        existing_lookup.count_total, 0,
                        "occupied entry must not rehash a full propagation table"
                    );
                    assert_eq!(wire.capacity(), before);
                    assert_eq!(
                        wire.len(),
                        route_headers + 5 + usize::from(trace) + usize::from(correlation)
                    );
                    assert_eq!(wire[header::CONTENT_LENGTH], "value");
                }
            }
        }
    }
    #[test]
    fn correlation_rejects_invalid_values_without_changing_the_error_kind() {
        let client = reqwest::Client::new();
        let request = client.post("http://127.0.0.1/").build().unwrap();
        let error = append_correlation(&client, request, Some("bad\r\nvalue".into())).unwrap_err();
        let old = client
            .post("http://127.0.0.1/")
            .header("x-client-request-id", "bad\r\nvalue")
            .build()
            .map_err(Error::http)
            .unwrap_err();
        assert_eq!(error.status(), old.status());
        assert_eq!(error.to_string(), old.to_string());
    }
    #[test]
    fn transformed_response_returns_upstream_slab_before_output_is_consumed() {
        let pool = BufferPool::new(1024, 1);
        let mut lease = pool.checkout();
        lease.data_mut().extend_from_slice(b"original response");
        let pointer = lease.data_mut().as_ptr();
        let (output, owner) = response_bytes(lease, Some(Bytes::from_static(b"converted")));
        assert!(owner.is_none());
        assert_eq!(pool.cached(), 1);
        let mut recycled = pool.checkout();
        assert_eq!(recycled.data_mut().as_ptr(), pointer);
        recycled.data_mut().extend_from_slice(b"reused");
        assert_eq!(output, "converted");
    }
    #[test]
    fn raw_response_retains_upstream_slab_and_recycles_after_all_references_drop() {
        let pool = BufferPool::new(1024, 1);
        let mut lease = pool.checkout();
        lease.data_mut().extend_from_slice(b"raw response");
        let (output, owner) = response_bytes(lease, None);
        assert_eq!(pool.cached(), 0);
        assert_eq!(output, "raw response");
        drop(output);
        assert_eq!(pool.cached(), 0);
        drop(owner);
        assert_eq!(pool.cached(), 1);
    }
}
