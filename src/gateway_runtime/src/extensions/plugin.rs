//! NGINX-style ordered Rust/JS modules. No unstable Rust dylib ABI.
use crate::{
    Error, Result,
    billing::{BillingInput, BillingRecord},
    protocol::ProtocolAdapter,
    sse::Event,
    state::{Phase, RequestState},
};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Instant};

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
    fn on_finish(&mut self, _ctx: &RequestContext) {}
}
pub trait Module: Send + Sync {
    fn name(&self) -> &str;
    fn create(&self) -> Box<dyn Filter>;
}
#[derive(Default, Clone)]
pub struct Registry {
    adapters: HashMap<String, Arc<dyn ProtocolAdapter>>,
    modules: HashMap<String, Arc<dyn Module>>,
    selectors: HashMap<String, Arc<dyn crate::routing::DeploymentSelector>>,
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
    pub fn register_selector(
        &mut self,
        selector: Arc<dyn crate::routing::DeploymentSelector>,
    ) -> Result<()> {
        let name = selector.name();
        if name.is_empty()
            || matches!(name, "weighted" | "least_inflight" | "priority")
            || self.selectors.contains_key(name)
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
    pub fn register_module(&mut self, m: Arc<dyn Module>) -> Result<()> {
        if self.modules.contains_key(m.name()) {
            return Err(Error::Config(format!("duplicate module {}", m.name())));
        }
        self.modules.insert(m.name().to_owned(), m);
        Ok(())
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
    validate_events(&events, max)?;
    let mut events = events;
    for filter in filters.iter_mut().filter(|f| f.needs_sse_events()) {
        if filter.batch_sse() {
            events = filter.on_events_async(ctx, events, max).await?;
            validate_events(&events, max)?;
            continue;
        }
        let mut next = Vec::new();
        let mut size = 0usize;
        for event in events {
            let output = if filter.asynchronous() {
                filter.on_event_async(ctx, event).await?
            } else {
                filter.on_event(ctx, event)?
            };
            for event in output {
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
