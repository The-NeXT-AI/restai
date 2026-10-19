use super::bridge::{self, Budget};
use super::{ScriptConfig, session::Session};
use crate::{
    Error, Result,
    billing::{BillingInput, BillingRecord},
    plugin::{Filter, Module as PluginModule, Registry, RequestContext},
    protocol::{
        Completion, Delta, GenerateRequest, ProtocolAdapter, RequestMetadata, StreamDecoder,
        StreamEncoder,
    },
    sse::Event,
};
use bytes::Bytes;
use futures_util::{StreamExt, future::BoxFuture};
use rquickjs::{
    Array, AsyncContext, AsyncRuntime, CatchResultExt, Ctx, Function, Object, Value as JsValue,
    prelude::{Func, Promised},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct Definition {
    pub(super) config: ScriptConfig,
    source: Arc<str>,
    hooks: [bool; 4],
    batch_events: bool,
    batch_deltas: bool,
    http: reqwest::Client,
    instances: Arc<Semaphore>,
    capabilities: Arc<super::standard::Capabilities>,
    pub(super) executor: Arc<super::executor::Executor>,
}
impl Definition {
    async fn session(&self) -> Result<Session> {
        Session::new(self.clone()).await
    }
}

pub(super) async fn install(
    registry: &mut Registry,
    configs: &[ScriptConfig],
    base: &Path,
) -> Result<()> {
    let mut staged = registry.clone();
    let mut names = std::collections::HashSet::new();
    for config in configs {
        config.validate()?;
        if !names.insert(&config.name) {
            return Err(Error::Config("duplicate JavaScript module name".into()));
        }
        let path = base.join(&config.path);
        if std::fs::metadata(&path)?.len() > 1024 * 1024 {
            return Err(Error::Config("JS source exceeds 1 MiB".into()));
        }
        let source: Arc<str> = std::fs::read_to_string(path)?.into();
        let mut def = Definition {
            capabilities: super::standard::Capabilities::open(config, base)?,
            executor: super::executor::Executor::shared()?,
            config: config.clone(),
            source,
            hooks: [false; 4],
            batch_events: false,
            batch_deltas: false,
            instances: Arc::new(Semaphore::new(config.max_instances)),
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .tcp_nodelay(true)
                .connect_timeout(Duration::from_millis(config.network.timeout_ms))
                .build()
                .map_err(Error::http)?,
        };
        let mut session = def.session().await?;
        (def.hooks, def.batch_events, def.batch_deltas) = session.exports(config.clone()).await?;
        session.close().await?;
        let def = Arc::new(def);
        if let Some(name) = &config.protocol {
            staged.register_adapter(Arc::new(JsAdapter {
                name: name.clone(),
                def: def.clone(),
            }))?;
        }
        if config.filter {
            staged.register_module(Arc::new(JsModule(def)))?;
        }
    }
    *registry = staged;
    Ok(())
}
fn js_error(error: impl std::fmt::Display) -> Error {
    Error::Plugin(error.to_string())
}
fn unsupported_sync<T>() -> Result<T> {
    Err(Error::Plugin(
        "JavaScript requires the async SDK method".into(),
    ))
}

pub(super) struct EngineSession {
    context: AsyncContext,
    _permit: OwnedSemaphorePermit,
    pub(super) runtime: AsyncRuntime,
    deadline: Arc<std::sync::Mutex<Instant>>,
    interrupts: Arc<AtomicUsize>,
    max_interrupts: usize,
    poisoned: bool,
    pub(super) cancel: CancellationToken,
    limit: usize,
    timeout: Duration,
}
impl EngineSession {
    pub(super) async fn new(def: Definition) -> Result<Self> {
        let permit = def
            .instances
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let runtime = AsyncRuntime::new().map_err(js_error)?;
        runtime.set_memory_limit(def.config.memory_limit).await;
        runtime.set_max_stack_size(def.config.stack_limit).await;
        let duration = Duration::from_millis(def.config.timeout_ms);
        let deadline = Arc::new(std::sync::Mutex::new(Instant::now() + duration));
        let cancel = CancellationToken::new();
        let interrupt_cancel = cancel.clone();
        let clock = deadline.clone();
        let interrupts = Arc::new(AtomicUsize::new(def.config.max_interrupts));
        let fuel = interrupts.clone();
        runtime
            .set_interrupt_handler(Some(Box::new(move || {
                interrupt_cancel.is_cancelled()
                    || fuel
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                        .is_err()
                    || clock.lock().map_or(true, |d| Instant::now() >= *d)
            })))
            .await;
        let (resolver, loader) = super::standard::loader();
        runtime.set_loader(resolver, loader).await;
        let context = AsyncContext::full(&runtime).await.map_err(js_error)?;
        let fetch_cancel = cancel.clone();
        let network_enabled = Arc::new(AtomicBool::new(false));
        let enabled = network_enabled.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let slots = Arc::new(Semaphore::new(def.config.network.max_concurrent));
        let policy = Arc::new(def.config.network.clone());
        let origins = Arc::new(
            policy
                .allow_origins
                .iter()
                .map(|o| reqwest::Url::parse(o).map_err(js_error))
                .collect::<Result<Vec<_>>>()?,
        );
        let http = def.http.clone();
        let source = def.source.clone();
        let std_config = def.config.clone();
        let std_caps = def.capabilities.clone();
        let std_enabled = enabled.clone();
        let standard_cancel = cancel.clone();
        timeout(
            duration,
            context.async_with(async move |ctx| -> Result<()> {
                let host = Func::from(move |url: String, options: JsValue| {
                    let options=bridge::from_js::<FetchOptions>(options,policy.max_request_bytes).map_err(js_error);
                    let (enabled, requests, slots, policy, http) = (
                        enabled.clone(),
                        requests.clone(),
                        slots.clone(),
                        policy.clone(),
                        http.clone(),
                    );
                    let cancel = fetch_cancel.clone();
                    let origins=origins.clone();
                    Promised::from(async move {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(Error::Plugin("fetch cancelled".into())),
                            result = async { fetch(FetchHost {http:&http,policy:&policy,enabled:&enabled,requests:&requests,slots:&slots,origins:&origins}, &url, options?).await } => result,
                        }.map_err(|e| {
                                rquickjs::Error::new_from_js_message(
                                    "fetch",
                                    "Response",
                                    e.to_string(),
                                )
                            })
                    })
                });
                ctx.globals().set("__fetch", host).map_err(js_error)?;
                ctx.globals()
                    .set("__parse_json", Func::from(parse_json))
                    .map_err(js_error)?;
                ctx.globals().set("__stateStringBytes",Func::from(|text:String| bridge::string_bytes(&text))).map_err(js_error)?;
                super::cache::eval(&ctx,"restai-internal-state",include_str!("scripts/runtime/state.js")).catch(&ctx).map_err(js_error)?;
                super::standard::install(&ctx, &std_config, std_caps, std_enabled, standard_cancel).map_err(js_error)?;
                super::host::install(&ctx,std_config.max_value_bytes).map_err(js_error)?;
                // Only allowlisted embedded modules; no OS/dynamic/file loader.
                super::cache::eval(&ctx,"restai-internal-fetch",FETCH_SHIM)
                    .catch(&ctx)
                    .map_err(js_error)?;
                let (module, promise) =
                    super::cache::declare(&ctx,"restai-user",&source)
                        .catch(&ctx)
                        .map_err(js_error)?
                        .eval()
                        .catch(&ctx)
                        .map_err(js_error)?;
                promise
                    .into_future::<()>()
                    .await
                    .catch(&ctx)
                    .map_err(js_error)?;
                let namespace = module.namespace().map_err(js_error)?;
                let protocol: JsValue = namespace.get("protocol").map_err(js_error)?;
                let hooks: JsValue = namespace.get("hooks").map_err(js_error)?;
                ctx.globals()
                    .set("__protocol", protocol)
                    .map_err(js_error)?;
                ctx.globals().set("__hooks", hooks).map_err(js_error)?;
                ctx.globals().set("__stateLimit",std_config.max_value_bytes).map_err(js_error)?;
                super::cache::eval(&ctx,"restai-internal-call",CALL_SHIM).catch(&ctx).map_err(js_error)?;
                Ok(())
            }),
        )
        .await
        .map_err(|_| Error::Timeout("JS module initialization"))??;
        if runtime.is_job_pending().await {
            return Err(Error::Plugin(
                "JS module left background work during initialization".into(),
            ));
        }
        network_enabled.store(true, Ordering::Relaxed);
        Ok(Self {
            context,
            _permit: permit,
            runtime,
            deadline,
            interrupts,
            max_interrupts: def.config.max_interrupts,
            poisoned: false,
            cancel,
            limit: def.config.max_value_bytes,
            timeout: duration,
        })
    }
    pub(super) async fn exports(&self, config: &ScriptConfig) -> Result<([bool; 4], bool, bool)> {
        self.context
            .with(|ctx| -> Result<([bool; 4], bool, bool)> {
                let mut hooks = [false; 4];
                let mut batch_events = false;
                let mut batch_deltas = false;
                if config.filter {
                    let object: Object = ctx.globals().get("__hooks").map_err(js_error)?;
                    for (i, name) in ["on_request", "on_response", "on_event", "on_billing"]
                        .iter()
                        .enumerate()
                    {
                        let value: JsValue = object.get(*name).map_err(js_error)?;
                        hooks[i] = value.is_function();
                        if !value.is_undefined() && !value.is_function() {
                            return Err(Error::Config(format!(
                                "JS hook {name} must be a function"
                            )));
                        }
                    }
                    let batch: JsValue = object.get("on_events").map_err(js_error)?;
                    if !batch.is_undefined() && !batch.is_function() {
                        return Err(Error::Config("on_events must be a function".into()));
                    }
                    batch_events = batch.is_function();
                    hooks[2] |= batch_events;
                    if !hooks.iter().any(|x| *x) {
                        return Err(Error::Config("JS hooks export is empty".into()));
                    }
                }
                if config.protocol.is_some() {
                    let object: Object = ctx.globals().get("__protocol").map_err(js_error)?;
                    let batch: JsValue = object.get("encode_deltas").map_err(js_error)?;
                    if !batch.is_undefined() && !batch.is_function() {
                        return Err(Error::Config("encode_deltas must be a function".into()));
                    }
                    batch_deltas = batch.is_function();
                    for name in [
                        "decode_request",
                        "encode_request",
                        "decode_response",
                        "encode_response",
                        "decode_event",
                        "encode_delta",
                        "finish",
                    ] {
                        if !object
                            .get::<_, JsValue>(name)
                            .map_err(js_error)?
                            .is_function()
                        {
                            return Err(Error::Config(format!("JS protocol missing {name}")));
                        }
                    }
                }
                Ok((hooks, batch_events, batch_deltas))
            })
            .await
    }
    pub(super) async fn call<
        T: Serialize + Sync + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        group: &str,
        method: &str,
        input: &T,
        state: &mut Value,
        context: &Value,
    ) -> Result<R> {
        if self.poisoned || self.cancel.is_cancelled() {
            return Err(Error::Plugin("JS session unavailable after failure".into()));
        }
        *self.deadline.lock().map_err(js_error)? = Instant::now() + self.timeout;
        self.interrupts
            .store(self.max_interrupts, Ordering::Relaxed);
        let max = self.limit;
        let cancel_on_failure = self.cancel.clone().drop_guard();
        let result = timeout(
            self.timeout,
            self.context.async_with(async move |ctx| -> Result<R> {
                let function: Function = ctx.globals().get("__call").map_err(js_error)?;
                let mut budget = Budget::new(max);
                let input = bridge::to_js(&ctx, input, &mut budget).map_err(js_error)?;
                let context = bridge::to_js(&ctx, context, &mut budget).map_err(js_error)?;
                let output: JsValue = function
                    .call((group, method, input, context))
                    .catch(&ctx)
                    .map_err(js_error)?;
                let output = if let Some(promise) = output.as_promise() {
                    promise
                        .clone()
                        .into_future::<JsValue>()
                        .await
                        .catch(&ctx)
                        .map_err(js_error)?
                } else {
                    output
                };
                let (result, output_bytes) =
                    bridge::from_js_measured(output, max).map_err(js_error)?;
                let size: Function = ctx.globals().get("__state_bytes").map_err(js_error)?;
                let state_size: usize = size.call(()).catch(&ctx).map_err(js_error)?;
                if output_bytes.saturating_add(state_size) > max {
                    return Err(Error::Limit("JS result/state bytes"));
                }
                Ok(result)
            }),
        )
        .await
        .map_err(|_| Error::Timeout("JS hook execution"))
        .and_then(|r| r);
        match result {
            Ok(output) => {
                if self.runtime.is_job_pending().await {
                    self.poisoned = true;
                    return Err(Error::Plugin(
                        "unawaited background work is not supported in JS hooks".into(),
                    ));
                }
                // State remains in its isolated VM and is charged on mutation.
                let _ = state;
                cancel_on_failure.disarm();
                Ok(output)
            }
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }
}
const CALL_SHIM: &str = r#"
(() => {
    const state=__makeState(__stateLimit);
    Object.defineProperty(globalThis,"__state_bytes",{value:state.size});
    Object.defineProperty(globalThis,"__state_append",{value:state.append});
    globalThis.__call=(group,name,input,context)=>(group==='protocol'?__protocol:__hooks)[name](input,state.value,context);
    delete globalThis.__makeState;delete globalThis.__stateLimit;
})();
"#;
const FETCH_SHIM: &str = r#"
globalThis.fetch = async (url, init = {}) => {
    const wire = await __fetch(String(url), init);
    let used = false;
    const consume = () => { if (used) throw new TypeError('body already consumed'); used = true; return wire.body; };
    const headers = Object.freeze({ get(name) { return wire.headers[String(name).toLowerCase()] ?? null; } });
    return Object.freeze({ status: wire.status, ok: wire.status >= 200 && wire.status < 300,
        url: wire.url, headers, get bodyUsed() { return used; },
        async text() { return consume(); }, async json() { return __hostModules.json.parse(consume()); }
    });
};
"#;
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FetchOptions {
    method: String,
    headers: std::collections::HashMap<String, String>,
    body: Option<String>,
}
impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            method: "GET".into(),
            headers: Default::default(),
            body: None,
        }
    }
}
#[derive(Serialize)]
struct FetchWire {
    status: u16,
    url: String,
    headers: std::collections::HashMap<String, String>,
    body: String,
    #[serde(skip)]
    limit: usize,
}
impl<'js> rquickjs::IntoJs<'js> for FetchWire {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<JsValue<'js>> {
        bridge::to_js(ctx, &self, &mut Budget::new(self.limit.saturating_mul(6)))
            .map_err(|e| rquickjs::Error::new_from_js_message("fetch", "Response", e.to_string()))
    }
}
struct FetchHost<'a> {
    http: &'a reqwest::Client,
    policy: &'a super::NetworkConfig,
    enabled: &'a AtomicBool,
    requests: &'a AtomicUsize,
    slots: &'a Arc<Semaphore>,
    origins: &'a [reqwest::Url],
}
async fn fetch(host: FetchHost<'_>, url: &str, options: FetchOptions) -> Result<FetchWire> {
    let FetchHost {
        http,
        policy,
        enabled,
        requests,
        slots,
        origins,
    } = host;
    if !enabled.load(Ordering::Relaxed) {
        return Err(Error::Plugin(
            "fetch is disabled during module initialization".into(),
        ));
    }
    if url.len() > 8192 {
        return Err(Error::Limit("JS fetch request bytes"));
    }
    let url = reqwest::Url::parse(url).map_err(js_error)?;
    if !["http", "https"].contains(&url.scheme())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !origins.iter().any(|origin| origin.origin() == url.origin())
    {
        return Err(Error::Plugin("fetch origin is not allowed".into()));
    }
    if requests.fetch_add(1, Ordering::Relaxed) >= policy.max_requests {
        return Err(Error::Limit("JS fetch request count"));
    }
    let _slot = slots.clone().try_acquire_owned().map_err(|_| Error::Busy)?;
    let init = options;
    let method = reqwest::Method::from_bytes(init.method.as_bytes()).map_err(js_error)?;
    if [reqwest::Method::CONNECT, reqwest::Method::TRACE].contains(&method) {
        return Err(Error::Plugin("fetch method is not allowed".into()));
    }
    let mut request = http
        .request(method, url.clone())
        .header("accept-encoding", "identity");
    if init.headers.len() > 64 {
        return Err(Error::Limit("JS fetch header count"));
    }
    for (name, value) in init.headers {
        let name = http::HeaderName::from_bytes(name.as_bytes()).map_err(js_error)?;
        if [
            "host",
            "connection",
            "content-length",
            "transfer-encoding",
            "proxy-authorization",
            "upgrade",
            "accept-encoding",
        ]
        .contains(&name.as_str())
        {
            return Err(Error::Plugin(
                "fetch transport header is not allowed".into(),
            ));
        }
        request = request.header(name, http::HeaderValue::from_str(&value).map_err(js_error)?);
    }
    if let Some(body) = init.body {
        if body.len() > policy.max_request_bytes {
            return Err(Error::Limit("JS fetch request bytes"));
        }
        request = request.body(body);
    }
    timeout(Duration::from_millis(policy.timeout_ms), async {
        let response = request.send().await.map_err(Error::http)?;
        let status = response.status().as_u16();
        if response
            .content_length()
            .is_some_and(|n| n > policy.max_response_bytes as u64)
        {
            return Err(Error::Limit("JS fetch response bytes"));
        }
        if response
            .headers()
            .get("content-encoding")
            .is_some_and(|v| v != "identity")
        {
            return Err(Error::Plugin(
                "compressed fetch responses unsupported".into(),
            ));
        }
        let mut headers = std::collections::HashMap::new();
        for (name, value) in response.headers() {
            if let Ok(value) = value.to_str() {
                headers.insert(name.as_str().to_owned(), value.to_owned());
            }
        }
        let mut chunks = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(Error::http)?;
            if body.len().saturating_add(chunk.len()) > policy.max_response_bytes {
                return Err(Error::Limit("JS fetch response bytes"));
            }
            body.extend_from_slice(&chunk);
        }
        let body = String::from_utf8(body).map_err(js_error)?;
        Ok(FetchWire {
            status,
            url: url.to_string(),
            headers,
            body,
            limit: policy.max_response_bytes.saturating_add(64 * 1024),
        })
    })
    .await
    .map_err(|_| Error::Timeout("JS fetch"))?
}

fn context(ctx: &RequestContext, fields: Option<&[String]>) -> Value {
    if let Some(fields) = fields {
        let mut out = serde_json::Map::new();
        for field in fields {
            let value = match field.as_str() {
                "request_id" => json!(ctx.id.to_string()),
                "route" => json!(ctx.route),
                "client_model" => json!(ctx.client_model),
                "phase" => json!(format!("{:?}", ctx.state.phase())),
                "billing" => json!(ctx.billing),
                "metadata" => json!(ctx.metadata),
                _ => continue,
            };
            out.insert(field.clone(), value);
        }
        return Value::Object(out);
    }
    json!({"request_id":ctx.id.to_string(),"route":ctx.route,"client_model":ctx.client_model,
        "phase":format!("{:?}",ctx.state.phase()),"billing":ctx.billing,"metadata":ctx.metadata})
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WireEvent {
    #[serde(default)]
    event: Option<String>,
    data: String,
    #[serde(default = "present")]
    data_present: bool,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    retry: Option<u64>,
    #[serde(default)]
    comments: Vec<String>,
}
fn present() -> bool {
    true
}
impl TryFrom<Event> for WireEvent {
    type Error = Error;
    fn try_from(event: Event) -> Result<Self> {
        Ok(Self {
            event: event.event,
            data: std::str::from_utf8(&event.data).map_err(js_error)?.into(),
            data_present: event.data_present,
            id: event.id,
            retry: event.retry,
            comments: event.comments,
        })
    }
}
impl From<WireEvent> for Event {
    fn from(w: WireEvent) -> Self {
        Self {
            event: w.event,
            data: Bytes::from(w.data),
            data_present: w.data_present,
            id: w.id,
            retry: w.retry,
            comments: w.comments,
        }
    }
}
struct JsModule(Arc<Definition>);
impl PluginModule for JsModule {
    fn name(&self) -> &str {
        &self.0.config.name
    }
    fn create(&self) -> Box<dyn Filter> {
        Box::new(JsFilter {
            def: self.0.clone(),
            session: None,
        })
    }
}
struct JsFilter {
    def: Arc<Definition>,
    session: Option<Session>,
}
impl JsFilter {
    async fn call_owned<
        T: Serialize + Sync + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &mut self,
        name: &str,
        input: T,
        ctx: &RequestContext,
    ) -> Result<(R, T)> {
        if self.session.is_none() {
            self.session = Some(self.def.session().await?);
        }
        self.session
            .as_mut()
            .unwrap()
            .call_owned(
                "hooks",
                name,
                input,
                context(ctx, self.def.config.context_fields.as_deref()),
            )
            .await
    }
}

impl Filter for JsFilter {
    fn needs_request_json(&self) -> bool {
        self.def.hooks[0]
    }
    fn needs_response_json(&self) -> bool {
        self.def.hooks[1]
    }
    fn needs_sse_events(&self) -> bool {
        self.def.hooks[2]
    }
    fn needs_billing(&self) -> bool {
        self.def.hooks[3]
    }
    fn asynchronous(&self) -> bool {
        true
    }
    fn on_request(&mut self, _: &mut RequestContext, _: &mut Value) -> Result<()> {
        unsupported_sync()
    }
    fn on_response(&mut self, _: &mut RequestContext, _: &mut Value) -> Result<()> {
        unsupported_sync()
    }
    fn on_event(&mut self, _: &mut RequestContext, _: Event) -> Result<Vec<Event>> {
        unsupported_sync()
    }
    fn on_billing(&mut self, _: &mut RequestContext, _: BillingInput<'_>) -> Result<()> {
        unsupported_sync()
    }
    fn on_request_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        input: &'a mut Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (output, original): (Option<Value>, Value) = self
                .call_owned("on_request", std::mem::take(input), ctx)
                .await?;
            *input = output.unwrap_or(original);
            if !self.def.hooks[1]
                && !self.def.hooks[2]
                && !self.def.hooks[3]
                && let Some(session) = self.session.take()
            {
                session.close().await?;
            }
            Ok(())
        })
    }
    fn on_response_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        input: &'a mut Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (output, original): (Option<Value>, Value) = self
                .call_owned("on_response", std::mem::take(input), ctx)
                .await?;
            *input = output.unwrap_or(original);
            Ok(())
        })
    }
    fn on_event_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        event: Event,
    ) -> BoxFuture<'a, Result<Vec<Event>>> {
        Box::pin(async move {
            let wire = WireEvent::try_from(event.clone())?;
            let output: Option<Vec<WireEvent>> = if self.def.batch_events {
                self.call_owned::<_, Option<Vec<WireEvent>>>("on_events", vec![wire], ctx)
                    .await?
                    .0
            } else {
                self.call_owned::<_, Option<Vec<WireEvent>>>("on_event", wire, ctx)
                    .await?
                    .0
            };
            Ok(output.map_or_else(
                || vec![event],
                |events| events.into_iter().map(Event::from).collect(),
            ))
        })
    }
    fn batch_sse(&self) -> bool {
        self.def.batch_events
    }
    fn on_events_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        events: Vec<Event>,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<Event>>> {
        Box::pin(async move {
            let wire: Vec<WireEvent> = events
                .iter()
                .cloned()
                .map(WireEvent::try_from)
                .collect::<Result<_>>()?;
            let (output, _): (Option<Vec<WireEvent>>, Vec<WireEvent>) =
                self.call_owned("on_events", wire, ctx).await?;
            let output = output
                .map(|v| v.into_iter().map(Event::from).collect())
                .unwrap_or(events);
            crate::plugin::validate_events(&output, max)?;
            Ok(output)
        })
    }
    fn on_billing_async<'a>(
        &'a mut self,
        ctx: &'a mut RequestContext,
        input: BillingInput<'a>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if input.source == "sse"
                && self
                    .def
                    .config
                    .billing_events
                    .as_ref()
                    .is_some_and(|names| {
                        !names.iter().any(|name| name == input.event.unwrap_or(""))
                    })
            {
                return Ok(());
            }
            let input = json!({"source":input.source,"protocol":input.protocol,"event":input.event,"data":std::str::from_utf8(input.data).map_err(js_error)?});
            let (update, _): (Option<BillingRecord>, Value) =
                self.call_owned("on_billing", input, ctx).await?;
            if let Some(update) = update {
                ctx.billing.merge(update);
            }
            Ok(())
        })
    }
}
struct JsAdapter {
    name: String,
    def: Arc<Definition>,
}
impl JsAdapter {
    async fn call<
        T: Serialize + Sync + Clone + Send + 'static,
        R: DeserializeOwned + Send + 'static,
    >(
        &self,
        method: &str,
        input: &T,
    ) -> Result<R> {
        let mut session = self.def.session().await?;
        let output = session
            .call("protocol", method, input, &mut json!({}), &json!({}))
            .await;
        let closed = session.close().await;
        let output = output?;
        closed?;
        Ok(output)
    }
}
impl ProtocolAdapter for JsAdapter {
    fn name(&self) -> &str {
        &self.name
    }
    fn asynchronous(&self) -> bool {
        true
    }
    fn request_metadata(&self, _: &Value, _: &str) -> Result<RequestMetadata> {
        unsupported_sync()
    }
    fn decode_request(&self, _: Value) -> Result<GenerateRequest> {
        unsupported_sync()
    }
    fn encode_request(&self, _: &GenerateRequest) -> Result<Value> {
        unsupported_sync()
    }
    fn decode_response(&self, _: Value) -> Result<Completion> {
        unsupported_sync()
    }
    fn encode_response(&self, _: &Completion) -> Result<Value> {
        unsupported_sync()
    }
    fn decode_request_buffer_async<'a>(
        &'a self,
        input: &'a mut [u8],
        _path: &'a str,
    ) -> BoxFuture<'a, Result<(RequestMetadata, GenerateRequest)>> {
        Box::pin(async move {
            let request: GenerateRequest = if self.def.config.raw_protocol {
                crate::json::raw::select(input, &[])?;
                let raw = std::str::from_utf8(input).map_err(js_error)?.to_owned();
                self.call("decode_request", &raw).await?
            } else {
                let input: Value = crate::json::from_mut_slice(input)?;
                self.call("decode_request", &input).await?
            };
            let metadata = RequestMetadata {
                model: request.model.clone(),
                stream: request.stream,
                include_usage: request.include_usage,
            };
            Ok((metadata, request))
        })
    }
    fn decode_response_buffer_async<'a>(
        &'a self,
        input: &'a mut [u8],
    ) -> BoxFuture<'a, Result<Completion>> {
        Box::pin(async move {
            if self.def.config.raw_protocol {
                crate::json::raw::select(input, &[])?;
                let raw = std::str::from_utf8(input).map_err(js_error)?.to_owned();
                self.call("decode_response", &raw).await
            } else {
                let input: Value = crate::json::from_mut_slice(input)?;
                self.call("decode_response", &input).await
            }
        })
    }
    fn request_metadata_async<'a>(
        &'a self,
        input: &'a Value,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<RequestMetadata>> {
        Box::pin(async move {
            let r: GenerateRequest = self.decode_request_async(input.clone()).await?;
            Ok(RequestMetadata {
                model: r.model,
                stream: r.stream,
                include_usage: r.include_usage,
            })
        })
    }
    fn decode_request_async(&self, input: Value) -> BoxFuture<'_, Result<GenerateRequest>> {
        Box::pin(async move {
            if self.def.config.raw_protocol {
                self.call("decode_request", &crate::json::to_string(&input)?)
                    .await
            } else {
                self.call("decode_request", &input).await
            }
        })
    }
    fn encode_request_async<'a>(
        &'a self,
        input: &'a GenerateRequest,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move { self.call("encode_request", input).await })
    }
    fn encode_response_async<'a>(&'a self, input: &'a Completion) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move { self.call("encode_response", input).await })
    }
    fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
        Box::new(JsDecoder {
            def: self.def.clone(),
            session: None,
            state: json!({}),
            complete: false,
            max,
        })
    }
    fn stream_encoder(
        &self,
        model: &str,
        include_usage: bool,
        max: usize,
    ) -> Box<dyn StreamEncoder> {
        Box::new(JsEncoder {
            def: self.def.clone(),
            session: None,
            state: json!({}),
            context: json!({"model":model,"include_usage":include_usage}),
            max,
        })
    }
}
struct JsDecoder {
    def: Arc<Definition>,
    session: Option<Session>,
    state: Value,
    complete: bool,
    max: usize,
}
impl JsDecoder {
    async fn call<T: Serialize + Sync + Clone + Send + 'static>(
        &mut self,
        method: &str,
        input: &T,
    ) -> Result<Vec<Delta>> {
        if self.session.is_none() {
            self.session = Some(self.def.session().await?);
        }
        let deltas: Vec<Delta> = self
            .session
            .as_mut()
            .expect("initialized")
            .call("protocol", method, input, &mut self.state, &json!({}))
            .await?;
        if deltas.len() > 1024 || crate::json::to_vec(&deltas)?.len() > self.max {
            return Err(Error::Limit("JS protocol delta expansion"));
        }
        if deltas.iter().any(|d| matches!(d, Delta::End)) {
            self.complete = true;
        }
        Ok(deltas)
    }
}
impl StreamDecoder for JsDecoder {
    fn asynchronous(&self) -> bool {
        true
    }
    fn decode(&mut self, _: Event) -> Result<Vec<Delta>> {
        unsupported_sync()
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        unsupported_sync()
    }
    fn decode_async(&mut self, event: Event) -> BoxFuture<'_, Result<Vec<Delta>>> {
        Box::pin(async move {
            let event = WireEvent::try_from(event)?;
            self.call("decode_event", &event).await
        })
    }
    fn finish_async(&mut self) -> BoxFuture<'_, Result<Vec<Delta>>> {
        Box::pin(async move { self.call("finish", &Value::Null).await })
    }
    fn is_complete(&self) -> bool {
        self.complete
    }
}
struct JsEncoder {
    def: Arc<Definition>,
    session: Option<Session>,
    state: Value,
    context: Value,
    max: usize,
}
impl StreamEncoder for JsEncoder {
    fn asynchronous(&self) -> bool {
        true
    }
    fn encode(&mut self, _: Delta) -> Result<Vec<Event>> {
        unsupported_sync()
    }
    fn encode_many_async<'a>(
        &'a mut self,
        deltas: Vec<Delta>,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<Event>>> {
        Box::pin(async move {
            if !self.def.batch_deltas {
                let mut out = Vec::new();
                let mut size = 0usize;
                for delta in deltas {
                    crate::plugin::append_events(
                        &mut out,
                        self.encode_async(delta).await?,
                        &mut size,
                        self.max.min(max),
                    )?;
                }
                return Ok(out);
            }
            if self.session.is_none() {
                self.session = Some(self.def.session().await?);
            }
            let events: Vec<WireEvent> = self
                .session
                .as_mut()
                .unwrap()
                .call(
                    "protocol",
                    "encode_deltas",
                    &deltas,
                    &mut self.state,
                    &self.context,
                )
                .await?;
            let events: Vec<Event> = events.into_iter().map(Event::from).collect();
            crate::plugin::validate_events(&events, self.max.min(max))?;
            Ok(events)
        })
    }
    fn encode_async(&mut self, delta: Delta) -> BoxFuture<'_, Result<Vec<Event>>> {
        Box::pin(async move {
            if self.session.is_none() {
                self.session = Some(self.def.session().await?);
            }
            let events: Vec<WireEvent> = self
                .session
                .as_mut()
                .expect("initialized")
                .call(
                    "protocol",
                    "encode_delta",
                    &delta,
                    &mut self.state,
                    &self.context,
                )
                .await?;
            let events: Vec<Event> = events.into_iter().map(Event::from).collect();
            crate::plugin::validate_events(&events, self.max)?;
            Ok(events)
        })
    }
}

// Direct Rust-to-JS object transfer: no stringify + JS JSON.parse input bridge.
// Reject integers outside JS's safe range rather than corrupt token counts.
pub(super) fn to_js<'js>(ctx: &Ctx<'js>, value: &Value, depth: usize) -> Result<JsValue<'js>> {
    if depth > 64 {
        return Err(Error::Limit("JS value depth"));
    }
    Ok(match value {
        Value::Null => JsValue::new_null(ctx.clone()),
        Value::Bool(v) => JsValue::new_bool(ctx.clone(), *v),
        Value::Number(v) => {
            if v.as_u64().is_some_and(|v| v > 9_007_199_254_740_991)
                || v.as_i64().is_some_and(|v| v < -9_007_199_254_740_991)
            {
                return Err(Error::Plugin(
                    "integer exceeds JavaScript safe range; use decimal text".into(),
                ));
            }
            JsValue::new_float(
                ctx.clone(),
                v.as_f64()
                    .ok_or_else(|| Error::Plugin("invalid number".into()))?,
            )
        }
        Value::String(v) => rquickjs::String::from_str(ctx.clone(), v)
            .map_err(js_error)?
            .into_value(),
        Value::Array(values) => {
            let out = Array::new(ctx.clone()).map_err(js_error)?;
            for (index, value) in values.iter().enumerate() {
                out.set(index, to_js(ctx, value, depth + 1)?)
                    .map_err(js_error)?;
            }
            out.into_value()
        }
        Value::Object(values) => {
            let out = Object::new(ctx.clone()).map_err(js_error)?;
            for (key, value) in values {
                out.prop(
                    key.as_str(),
                    rquickjs::object::Property::from(to_js(ctx, value, depth + 1)?)
                        .writable()
                        .configurable()
                        .enumerable(),
                )
                .map_err(js_error)?;
            }
            out.into_value()
        }
    })
}

fn parse_json<'js>(ctx: Ctx<'js>, data: String) -> rquickjs::Result<JsValue<'js>> {
    let value: Value = crate::json::from_str(&data)
        .map_err(|e| rquickjs::Error::new_from_js_message("JSON", "Value", e.to_string()))?;
    to_js(&ctx, &value, 0)
        .map_err(|e| rquickjs::Error::new_from_js_message("JSON", "Value", e.to_string()))
}

impl Drop for EngineSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
#[path = "tests/engine.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/standard_library.rs"]
mod standard_tests;
