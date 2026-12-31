//! NGINX-style ordered Rust/JS modules. No unstable Rust dylib ABI.
use crate::{
    Error, Result,
    billing::{BillingInput, BillingRecord},
    protocol::ProtocolAdapter,
    sse::Event,
    state::{Phase, RequestState},
};
use futures_util::future::BoxFuture;
use http::{HeaderMap, StatusCode, Uri};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Instant};

/// Public WS hook metadata. Never exposes URLs, transport headers or credentials.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WebSocketSession {
    pub client_protocol: String,
    pub upstream_protocol: String,
    pub model: String,
}
/// Client hooks run before conversion; upstream hooks after trusted usage is read,
/// but before conversion. Neither direction grants access to the financial meter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSocketDirection {
    Client,
    Upstream,
}

pub struct RequestContext {
    pub id: u64,
    pub route: String,
    pub client_model: String,
    pub state: RequestState,
    pub metadata: HashMap<String, Value>,
    pub billing: BillingRecord,
    pub started: Instant,
}
impl RequestContext {
    pub fn new(id: u64, route: String) -> Self {
        Self {
            id,
            route,
            client_model: String::new(),
            state: RequestState::default(),
            metadata: HashMap::new(),
            billing: BillingRecord::default(),
            started: Instant::now(),
        }
    }
}
/// Hooks must be nonblocking and bounded. A factory creates fresh mutable state
/// per request. User modules are trusted native code, not a security sandbox.
pub trait Filter: Send {
    /// Opt out to keep unrelated wire paths entirely unparsed. Defaults preserve
    /// compatibility with existing plugins that override JSON hooks.
    fn needs_request_json(&self) -> bool {
        true
    }
    /// Opt in to fully encoded inference JSON after HTTP preparation. This
    /// hook uses the same per-request instance as ingress and response hooks.
    fn needs_upstream_json(&self) -> bool {
        false
    }
    fn on_upstream_request(&mut self, _ctx: &mut RequestContext, _json: &mut Value) -> Result<()> {
        Ok(())
    }
    fn on_upstream_request_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        input: &'a mut Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.on_upstream_request(ctx, input) })
    }
    fn needs_response_json(&self) -> bool {
        true
    }
    fn needs_sse_events(&self) -> bool {
        true
    }
    fn on_request(&mut self, _ctx: &mut RequestContext, _json: &mut Value) -> Result<()> {
        Ok(())
    }
    fn on_response(&mut self, _ctx: &mut RequestContext, _json: &mut Value) -> Result<()> {
        Ok(())
    }
    fn on_event(&mut self, _ctx: &mut RequestContext, event: Event) -> Result<Vec<Event>> {
        Ok(vec![event])
    }
    /// Drain any held events once at the end of a successfully decoded HTTP
    /// SSE stream, including clean EOF without a protocol marker. Runs after
    /// this filter's last input and before on_finish. Output passes through
    /// subsequent SSE filters. Hold or flush before an in-band terminator in
    /// on_event if the client must receive buffered text before that marker.
    /// Not a cleanup hook: cancellation and failed streams can skip this.
    fn on_sse_end(&mut self, _ctx: &mut RequestContext) -> Result<Vec<Event>> {
        Ok(Vec::new())
    }
    /// Observe raw upstream data before conversion. Disabled unless requested.
    fn needs_billing(&self) -> bool {
        false
    }
    fn on_billing(&mut self, _ctx: &mut RequestContext, _input: BillingInput<'_>) -> Result<()> {
        Ok(())
    }
    fn asynchronous(&self) -> bool {
        false
    }
    fn on_request_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        json: &'a mut Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.on_request(ctx, json) })
    }
    fn on_response_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        json: &'a mut Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.on_response(ctx, json) })
    }
    fn on_event_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        event: Event,
    ) -> BoxFuture<'a, Result<Vec<Event>>> {
        Box::pin(async move { self.on_event(ctx, event) })
    }
    fn on_sse_end_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
    ) -> BoxFuture<'a, Result<Vec<Event>>> {
        Box::pin(async move { self.on_sse_end(ctx) })
    }
    fn on_billing_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        input: BillingInput<'a>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.on_billing(ctx, input) })
    }
    fn batch_sse(&self) -> bool {
        false
    }
    fn on_events_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        events: Vec<Event>,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<Event>>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let mut size = 0usize;
            for event in events {
                append_events(
                    &mut out,
                    self.on_event_async(ctx, event).await?,
                    &mut size,
                    max,
                )?;
            }
            Ok(out)
        })
    }
    /// Explicit opt-in. Existing HTTP/SSE hooks never run on WS frames.
    fn needs_websocket(&self) -> bool {
        false
    }
    fn on_ws_open(&mut self, _ctx: &mut RequestContext, _session: &WebSocketSession) -> Result<()> {
        Ok(())
    }
    fn on_ws_message(
        &mut self,
        _ctx: &mut RequestContext,
        _direction: WebSocketDirection,
        message: Value,
    ) -> Result<Vec<Value>> {
        Ok(vec![message])
    }
    /// Best-effort async companion runs on accepted sessions, followed by RAII on_finish.
    fn on_ws_close(&mut self, _ctx: &RequestContext) -> Result<()> {
        Ok(())
    }
    fn on_ws_open_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        session: &'a WebSocketSession,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.on_ws_open(ctx, session) })
    }
    fn on_ws_message_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        direction: WebSocketDirection,
        message: Value,
    ) -> BoxFuture<'a, Result<Vec<Value>>> {
        Box::pin(async move { self.on_ws_message(ctx, direction, message) })
    }
    fn on_ws_close_async<'a>(&'a mut self, ctx: &'a RequestContext) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.on_ws_close(ctx) })
    }
    fn on_finish(&mut self, _ctx: &RequestContext) {}
}
pub trait Module: Send + Sync {
    fn name(&self) -> &str;
    fn create(&self) -> Box<dyn Filter>;
}

/// The client URI and the selected protocol pair for a chat or remote count call.
pub struct HttpContext<'a> {
    pub uri: &'a Uri,
    pub client_protocol: &'a str,
    pub upstream_protocol: &'a str,
}

/// Handling for an upstream 4xx or 5xx response from an opted-in route.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HttpErrorBody {
    #[default]
    Sanitized,
    /// Relay a complete, bounded, uncompressed JSON object from a trusted
    /// same-protocol upstream. Invalid bodies and known secret echoes fall
    /// back to the sanitized gateway error.
    UpstreamJson,
}

/// An optional replacement for a fully encoded inference request. Only a
/// trusted in-process policy can supply credentials. Destination, proxy and
/// framing remain under gateway control.
pub struct PreparedInference {
    pub body: bytes::Bytes,
    pub headers: HeaderMap,
}

/// Per-request observer for raw bytes before decoding, including SSE. Must
/// not block. Dropped at EOF, error or cancellation.
pub trait InferenceObserver: Send + Sync {
    fn headers(&mut self, status: StatusCode, headers: &HeaderMap);
    fn chunk(&mut self, data: &[u8]);
}

/// HTTP policy hooks for inference and remote token counts.
pub trait HttpPolicy: Send + Sync {
    /// Opt into replaying the prepared body, query and header overrides on
    /// another deployment in a validated tiered retry group. Leave disabled
    /// for per-target credentials, request signatures and stateful operations.
    fn allow_deployment_replay(&self) -> bool {
        false
    }

    /// Called once per physical inference dispatch, including retries. The ID
    /// is the configured deployment, after admission and circuit checks.
    fn upstream_deployment(&self, _deployment: &str) {}

    /// For shared static credential pools only. A 401/403 then counts as a
    /// deployment failure under its configured threshold and cooldown.
    /// Leave disabled when rejection can depend on the end user.
    fn credential_auth_failures(&self) -> bool {
        false
    }

    /// Prepare a routed request with its actual deployment and endpoint.
    /// The URL includes the configured query and must be treated as sensitive.
    /// Overrides must preserve wire model and stream semantics.
    fn prepare_deployment<'a>(
        &'a self,
        context: &'a HttpContext<'_>,
        _deployment: &'a str,
        _url: &'a str,
        client_headers: &'a HeaderMap,
        body: &'a crate::buffer::BufferChain,
    ) -> Option<BoxFuture<'a, Result<PreparedInference>>> {
        self.prepare_inference(context, client_headers, body)
    }

    /// Observe each client inference attempt or outbound WebSocket handshake
    /// after authentication, header filtering and per-request overrides.
    /// Both maps may contain credentials. Never log or retain sensitive values.
    fn upstream_headers(&self, _client: &HeaderMap, _outbound: &HeaderMap) {}

    /// Return false to require strict conversion on this route. The host
    /// must resolve stateful references before dispatch in either mode.
    fn compatible_conversion(&self) -> bool {
        true
    }

    /// Trusted handshake credentials and application headers only. The gateway
    /// retains ownership of the URI, upgrade negotiation and transport headers.
    fn websocket_headers(
        &self,
        _context: &HttpContext<'_>,
        _client_headers: &HeaderMap,
        _output: &mut HeaderMap,
    ) -> Result<()> {
        Ok(())
    }

    /// Runs after conversion, before request limits, accounting and dispatch.
    /// Only invoked for inference. Keep model and streaming semantics intact.
    fn prepare_inference<'a>(
        &'a self,
        _context: &'a HttpContext<'_>,
        _client_headers: &'a HeaderMap,
        _body: &'a crate::buffer::BufferChain,
    ) -> Option<BoxFuture<'a, Result<PreparedInference>>> {
        None
    }

    fn observe_inference(
        &self,
        _context: &HttpContext<'_>,
        _client_headers: &HeaderMap,
        _body: &crate::buffer::BufferChain,
    ) -> Option<Box<dyn InferenceObserver>> {
        None
    }

    /// The query starts with the configured upstream query. Returned headers
    /// overlay adapter defaults, subject to gateway transport and auth rules.
    fn request(
        &self,
        _context: &HttpContext<'_>,
        _client_headers: &HeaderMap,
        _upstream_query: &mut Option<String>,
        _upstream_headers: &mut HeaderMap,
    ) -> Result<()> {
        Ok(())
    }

    /// Choose response headers and optionally request upstream JSON error relay.
    fn response(
        &self,
        _context: &HttpContext<'_>,
        _status: StatusCode,
        _upstream_headers: &HeaderMap,
        _downstream_headers: &mut HeaderMap,
    ) -> HttpErrorBody {
        HttpErrorBody::Sanitized
    }
}

#[derive(Default, Clone)]
pub struct Registry {
    pub(crate) import_policy: crate::config::federation::ImportPolicy,
    adapters: HashMap<String, Arc<dyn ProtocolAdapter>>,
    modules: HashMap<String, Arc<dyn Module>>,
    http_policies: HashMap<String, Arc<dyn HttpPolicy>>,
    selectors: HashMap<String, Arc<dyn crate::routing::DeploymentSelector>>,
    pub(crate) traffic: HashMap<String, Arc<dyn crate::routing::TrafficPolicyFactory>>,
    strategies: HashMap<String, Arc<dyn crate::routing::RoutingStrategyFactory>>,
    server_tools: Option<Arc<crate::server_tools::ServerToolsConfig>>,
}
impl Registry {
    /// Install declarative HTTP MCP tools. Definitions and sessions are pinned per authenticated run.
    pub fn register_server_tools(
        &mut self,
        config: crate::server_tools::ServerToolsConfig,
    ) -> Result<()> {
        if self.server_tools.is_some() {
            return Err(Error::Config("server_tools already registered".into()));
        }
        self.server_tools = Some(Arc::new(config));
        Ok(())
    }
    pub(crate) fn replace_server_tools(
        &mut self,
        config: Option<Arc<crate::server_tools::ServerToolsConfig>>,
    ) {
        self.server_tools = config;
    }
    pub fn server_tools(&self) -> Option<&Arc<crate::server_tools::ServerToolsConfig>> {
        self.server_tools.as_ref()
    }
    pub fn builtins() -> Self {
        let mut registry = Self::default();
        for protocol in crate::protocol::realtime::Protocol::all()
            .into_iter()
            .filter(|p| p.enabled())
        {
            registry
                .register_adapter(
                    crate::protocol::builtin_adapter(protocol.name())
                        .expect("compiled WebSocket adapter"),
                )
                .expect("unique WebSocket adapter");
        }
        for protocol in [
            crate::protocol::WireProtocol::Openai,
            crate::protocol::WireProtocol::Anthropic,
            crate::protocol::WireProtocol::Gemini,
        ]
        .into_iter()
        .filter(|p| p.is_enabled())
        {
            registry
                .register_adapter(
                    crate::protocol::builtin_adapter(protocol.name()).expect("compiled builtin"),
                )
                .expect("unique builtin");
        }
        if crate::protocol::WireProtocol::Openai.is_enabled() {
            registry
                .register_adapter(
                    crate::protocol::builtin_adapter("openai-responses")
                        .expect("compiled responses"),
                )
                .expect("unique responses");
        }
        if crate::protocol::WireProtocol::Gemini.is_enabled() {
            registry
                .register_adapter(
                    crate::protocol::builtin_adapter("gemini-interactions")
                        .expect("compiled interactions"),
                )
                .expect("unique interactions");
        }
        for spec in crate::protocol::operations::specs() {
            registry
                .register_adapter(
                    crate::protocol::builtin_adapter(spec.name)
                        .expect("compiled endpoint operation"),
                )
                .expect("unique endpoint operation");
        }
        registry
    }
    pub fn register_adapter(&mut self, a: Arc<dyn ProtocolAdapter>) -> Result<()> {
        if self.adapters.contains_key(a.name()) {
            return Err(Error::Config(format!("duplicate adapter {}", a.name())));
        }
        self.adapters.insert(a.name().to_owned(), a);
        Ok(())
    }
    pub fn register_traffic_policy(
        &mut self,
        factory: Arc<dyn crate::routing::TrafficPolicyFactory>,
    ) -> Result<()> {
        let name = factory.name();
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || matches!(
                name,
                "weighted" | "least_inflight" | "priority" | "fixed" | "restai.tiered_v1"
            )
            || self.traffic.contains_key(name)
            || self.selectors.contains_key(name)
            || self.strategies.contains_key(name)
        {
            return Err(Error::Config("duplicate or invalid traffic policy".into()));
        }
        self.traffic.insert(name.to_owned(), factory);
        Ok(())
    }
    pub fn register_selector(
        &mut self,
        selector: Arc<dyn crate::routing::DeploymentSelector>,
    ) -> Result<()> {
        let name = selector.name();
        if name.is_empty()
            || matches!(name, "weighted" | "least_inflight" | "priority" | "fixed")
            || self.traffic.contains_key(name)
            || name == "restai.tiered_v1"
            || self.selectors.contains_key(name)
            || self.strategies.contains_key(name)
        {
            return Err(Error::Config(
                "duplicate/reserved deployment selector".into(),
            ));
        }
        self.selectors.insert(name.into(), selector);
        Ok(())
    }
    pub(crate) fn selector(
        &self,
        name: &str,
    ) -> Result<Arc<dyn crate::routing::DeploymentSelector>> {
        self.selectors
            .get(name)
            .cloned()
            .ok_or_else(|| Error::Config(format!("unknown deployment selector {name}")))
    }
    pub fn register_strategy(
        &mut self,
        factory: Arc<dyn crate::routing::RoutingStrategyFactory>,
    ) -> Result<()> {
        let name = factory.name();
        if name.is_empty()
            || name.len() > 128
            || self.traffic.contains_key(name)
            || name == "restai.tiered_v1"
            || matches!(name, "weighted" | "least_inflight" | "priority" | "fixed")
            || self.selectors.contains_key(name)
            || self.strategies.contains_key(name)
        {
            return Err(Error::Config("duplicate/reserved routing strategy".into()));
        }
        self.strategies.insert(name.into(), factory);
        Ok(())
    }
    pub(crate) fn strategy(
        &self,
        name: &str,
    ) -> Result<Arc<dyn crate::routing::RoutingStrategyFactory>> {
        self.strategies
            .get(name)
            .cloned()
            .ok_or_else(|| Error::Config(format!("unknown routing strategy {name}")))
    }
    pub fn register_module(&mut self, m: Arc<dyn Module>) -> Result<()> {
        if self.modules.contains_key(m.name()) {
            return Err(Error::Config(format!("duplicate module {}", m.name())));
        }
        self.modules.insert(m.name().to_owned(), m);
        Ok(())
    }

    /// Bind an HTTP policy to an exact inference route path. Native remote
    /// count requests use the policy of the inference route they resolve to.
    pub fn register_http_policy(&mut self, path: &str, policy: Arc<dyn HttpPolicy>) -> Result<()> {
        if !path.starts_with('/')
            || path
                .parse::<Uri>()
                .ok()
                .is_none_or(|uri| uri.path() != path)
        {
            return Err(Error::Config("HTTP policy requires a route path".into()));
        }
        if self.http_policies.contains_key(path) {
            return Err(Error::Config(format!("duplicate HTTP policy for {path}")));
        }
        self.http_policies.insert(path.into(), policy);
        Ok(())
    }

    pub(crate) fn http_policy(&self, path: &str) -> Option<Arc<dyn HttpPolicy>> {
        self.http_policies.get(path).cloned()
    }
    pub fn adapter(&self, name: &str) -> Result<Arc<dyn ProtocolAdapter>> {
        self.adapters.get(name).cloned().ok_or_else(|| {
            let disabled = [
                crate::protocol::WireProtocol::Openai,
                crate::protocol::WireProtocol::Anthropic,
                crate::protocol::WireProtocol::Gemini,
            ]
            .into_iter()
            .any(|protocol| protocol.name() == name && !protocol.is_enabled());
            Error::Config(if disabled {
                format!("protocol {name} is not compiled; enable protocol-{name}")
            } else {
                format!("unknown protocol {name}")
            })
        })
    }
    pub fn validate_modules(&self, names: &[String]) -> Result<()> {
        for name in names {
            if !self.modules.contains_key(name) {
                return Err(Error::Config(format!("unknown module {name}")));
            }
        }
        Ok(())
    }
    pub(crate) fn validate_websocket_modules(&self, names: &[String]) -> Result<()> {
        for filter in self.filters(names)? {
            if !filter.needs_websocket() {
                return Err(Error::Config(
                    "WebSocket filters must explicitly implement WS hooks".into(),
                ));
            }
        }
        Ok(())
    }
    /// Use the same final checks for externally encoded JSON transports.
    /// This is an independent dispatch. Normal inference uses its live filters.
    pub async fn prepare_upstream_json(
        &self,
        names: &[String],
        path: &str,
        input: Value,
    ) -> Result<bytes::Bytes> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static IDS: AtomicU64 = AtomicU64::new(1);
        struct Dispatch {
            ctx: RequestContext,
            filters: Vec<Box<dyn Filter>>,
        }
        impl Drop for Dispatch {
            fn drop(&mut self) {
                for filter in self.filters.iter_mut().rev() {
                    filter.on_finish(&self.ctx);
                }
            }
        }
        let mut dispatch = Dispatch {
            ctx: RequestContext::new(IDS.fetch_add(1, Ordering::Relaxed), path.into()),
            filters: self.filters(names)?,
        };
        if dispatch.filters.iter().any(|f| !f.needs_upstream_json()) {
            return Err(Error::Config("expected upstream JSON filters".into()));
        }
        dispatch.ctx.state.advance(Phase::Reading)?;
        dispatch.ctx.state.advance(Phase::Routing)?;
        dispatch.ctx.client_model = input["model"].as_str().unwrap_or_default().into();
        filter_upstream_json(&mut dispatch.filters, &mut dispatch.ctx, input).await
    }

    pub fn filters(&self, names: &[String]) -> Result<Vec<Box<dyn Filter>>> {
        names
            .iter()
            .map(|n| {
                self.modules
                    .get(n)
                    .map(|m| m.create())
                    .ok_or_else(|| Error::Config(format!("unknown module {n}")))
            })
            .collect()
    }
}
pub(crate) async fn filter_upstream_json(
    filters: &mut [Box<dyn Filter>],
    ctx: &mut RequestContext,
    mut value: Value,
) -> Result<bytes::Bytes> {
    // These controls have already been used for routing, response framing
    // and admission. In particular an MCP continuation has a per-round cap.
    const CONTROLS: [&str; 7] = [
        "/model",
        "/stream",
        "/max_tokens",
        "/max_output_tokens",
        "/max_completion_tokens",
        "/generationConfig/maxOutputTokens",
        "/generation_config/max_output_tokens",
    ];
    let mut tool_limit = value.get("max_tool_calls").cloned();
    let original = CONTROLS.map(|p| value.pointer(p).cloned());
    for filter in filters {
        if !filter.needs_upstream_json() {
            continue;
        }
        if filter.asynchronous() {
            filter.on_upstream_request_async(ctx, &mut value).await?;
        } else {
            filter.on_upstream_request(ctx, &mut value)?;
        }
        // A protocol bridge may project a stricter hosted-search limit.
        // Once present, no subsequent filter may remove or raise it.
        if value.get("max_tool_calls") != tool_limit.as_ref() {
            let Some(next) = value["max_tool_calls"].as_u64().filter(|n| *n > 0) else {
                return Err(Error::Plugin("invalid tool limit".into()));
            };
            if tool_limit
                .as_ref()
                .is_some_and(|old| old.as_u64().is_none_or(|n| next > n))
            {
                return Err(Error::Plugin("upstream filter raised tool limit".into()));
            }
            tool_limit = Some(next.into());
        }
        if !value.is_object()
            || CONTROLS
                .iter()
                .zip(&original)
                .any(|(p, v)| value.pointer(p) != v.as_ref())
        {
            return Err(Error::Plugin(
                "upstream filter changed model, stream or output limits".into(),
            ));
        }
    }
    Ok(serde_json::to_vec(&value)?.into())
}

pub use restai_kernel::events::{append_events, validate_events};
pub fn filter_events(
    filters: &mut [Box<dyn Filter>],
    ctx: &mut RequestContext,
    events: Vec<Event>,
    max: usize,
) -> Result<Vec<Event>> {
    validate_events(&events, max)?;
    let mut events = events;
    for filter in filters {
        if !filter.needs_sse_events() {
            continue;
        }
        let mut next = Vec::new();
        let mut size = 0usize;
        for event in events {
            for event in filter.on_event(ctx, event)? {
                size = size.saturating_add(event.encoded_len()?);
                if size > max || next.len() >= 1024 {
                    return Err(Error::Limit("plugin event expansion"));
                }
                next.push(event);
            }
        }
        events = next;
    }
    Ok(events)
}
pub(crate) fn finalize(ctx: &mut RequestContext) {
    if !matches!(
        ctx.state.phase(),
        Phase::Completed | Phase::Failed | Phase::Cancelled
    ) {
        let p = Phase::Cancelled;
        let _ = ctx.state.advance(p);
    }
}

/// Async companion preserves native synchronous hooks without boxing per-event
/// futures when a native-only chain is used.
pub async fn filter_events_async(
    filters: &mut [Box<dyn Filter>],
    ctx: &mut RequestContext,
    events: Vec<Event>,
    max: usize,
) -> Result<Vec<Event>> {
    if !filters
        .iter()
        .any(|f| f.asynchronous() && f.needs_sse_events())
    {
        return filter_events(filters, ctx, events, max);
    }
    run_sse_filters(filters, ctx, events, max, false).await
}

/// Process the final (possibly empty) input batch. Each filter gets the
/// previous stage's entire output, including its tail, before it drains itself.
/// Do not run this on an error, or pass an already filtered batch here.
pub async fn finish_sse_async(
    filters: &mut [Box<dyn Filter>],
    ctx: &mut RequestContext,
    events: Vec<Event>,
    max: usize,
) -> Result<Vec<Event>> {
    run_sse_filters(filters, ctx, events, max, true).await
}

async fn run_sse_filters(
    filters: &mut [Box<dyn Filter>],
    ctx: &mut RequestContext,
    mut events: Vec<Event>,
    max: usize,
    last: bool,
) -> Result<Vec<Event>> {
    validate_events(&events, max)?;
    for filter in filters.iter_mut().filter(|f| f.needs_sse_events()) {
        if filter.batch_sse() {
            events = filter.on_events_async(ctx, events, max).await?;
            validate_events(&events, max)?;
        } else {
            let mut next = Vec::new();
            let mut size = 0usize;
            for event in events {
                let output = if filter.asynchronous() {
                    filter.on_event_async(ctx, event).await?
                } else {
                    filter.on_event(ctx, event)?
                };
                append_events(&mut next, output, &mut size, max)?;
            }
            events = next;
        }
        if last {
            let mut tail = if filter.asynchronous() {
                filter.on_sse_end_async(ctx).await?
            } else {
                filter.on_sse_end(ctx)?
            };
            if !tail.is_empty() {
                // A tail shares the final batch's byte and event budget.
                events.append(&mut tail);
                validate_events(&events, max)?;
            }
        }
    }
    Ok(events)
}
pub(crate) async fn observe_billing(
    filters: &mut [Box<dyn Filter>],
    ctx: &mut RequestContext,
    input: BillingInput<'_>,
    max: usize,
) -> Result<()> {
    ctx.billing.observe(input.protocol, input.data)?;
    for filter in filters.iter_mut().filter(|f| f.needs_billing()) {
        if filter.asynchronous() {
            filter.on_billing_async(ctx, input).await?;
        } else {
            filter.on_billing(ctx, input)?;
        }
        if crate::json::to_vec(&ctx.billing)?.len() > max {
            return Err(Error::Limit("billing metadata bytes"));
        }
    }
    Ok(())
}

/// Bound total output across a WS hook batch, not just each message.
pub fn validate_websocket_messages(messages: &[Value], max: usize) -> Result<()> {
    if messages.len() > 64 {
        return Err(Error::Limit("WebSocket plugin message count"));
    }
    let mut size = 0usize;
    for message in messages {
        if !message.is_object() {
            return Err(Error::Plugin("WS hooks must return JSON objects".into()));
        }
        size = size.saturating_add(crate::json::to_vec(message)?.len());
        if size > max {
            return Err(Error::Limit("WebSocket plugin expansion"));
        }
    }
    Ok(())
}
/// Ordered WS filters: fresh mutable instances per connection, no SSE envelopes.
pub async fn filter_websocket_async(
    filters: &mut [Box<dyn Filter>],
    ctx: &mut RequestContext,
    direction: WebSocketDirection,
    message: Value,
    max: usize,
) -> Result<Vec<Value>> {
    let mut messages = vec![message];
    validate_websocket_messages(&messages, max)?;
    for filter in filters.iter_mut().filter(|f| f.needs_websocket()) {
        let mut next = Vec::new();
        let mut size = 0usize;
        for message in messages {
            let output = if filter.asynchronous() {
                filter.on_ws_message_async(ctx, direction, message).await?
            } else {
                filter.on_ws_message(ctx, direction, message)?
            };
            validate_websocket_messages(&output, max)?;
            for message in output {
                size = size.saturating_add(crate::json::to_vec(&message)?.len());
                if size > max || next.len() >= 64 {
                    return Err(Error::Limit("WebSocket plugin expansion"));
                }
                next.push(message);
            }
        }
        messages = next;
    }
    Ok(messages)
}
