//! Request/attempt-local timing. No content is retained in telemetry data.
use super::super::{IncomingContext, TraceContext, TtftMode};
#[path = "owned.rs"]
mod owned;
use super::{CounterId as C, HistogramId as H, RequestReport, Runtime};
use crate::billing::BillingRecord;
use crate::json::Ref;
use opentelemetry::{
    Context, KeyValue,
    trace::{
        SpanContext, SpanId, SpanKind, Status, TraceContextExt, TraceFlags, TraceId, TraceState,
        Tracer,
    },
};
pub(crate) use owned::{OwnedRequest, OwnedSlot};
use parking_lot::Mutex;
use std::{
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Content {
    Text,
    Tool,
}
impl Content {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Tool => "tool_call",
        }
    }
}
fn nonempty(v: Ref<'_>) -> bool {
    v.as_str().is_some_and(|s| !s.is_empty())
}
fn content(protocol: &str, v: Ref<'_>) -> Option<Content> {
    if v.get("error").is_some() || v.at("type") == "error" {
        return None;
    }
    match protocol {
        "openai" => {
            for c in v.at("choices").as_array()? {
                let d = c.at("delta");
                if nonempty(d.at("content")) || nonempty(d.at("refusal")) {
                    return Some(Content::Text);
                }
                if d.at("tool_calls").as_array().is_some_and(|a| {
                    a.iter().any(|t| {
                        nonempty(t.at("function").at("name"))
                            || nonempty(t.at("function").at("arguments"))
                    })
                }) {
                    return Some(Content::Tool);
                }
            }
            None
        }
        "openai-responses" => match v.at("type").as_str()? {
            "response.output_text.delta" | "response.refusal.delta" if nonempty(v.at("delta")) => {
                Some(Content::Text)
            }
            "response.function_call_arguments.delta" if nonempty(v.at("delta")) => {
                Some(Content::Tool)
            }
            _ => None,
        },
        "anthropic" => {
            let d = if v.at("type") == "content_block_start" {
                v.at("content_block")
            } else {
                v.at("delta")
            };
            match d.at("type").as_str()? {
                "text" | "text_delta" if nonempty(d.at("text")) => Some(Content::Text),
                "tool_use" if nonempty(d.at("name")) => Some(Content::Tool),
                "input_json_delta" if nonempty(d.at("partial_json")) => Some(Content::Tool),
                _ => None,
            }
        }
        "gemini" => {
            for c in v.at("candidates").as_array()? {
                for p in c.at("content").at("parts").as_array().into_iter().flatten() {
                    if p.at("thought").as_bool() != Some(true) && nonempty(p.at("text")) {
                        return Some(Content::Text);
                    }
                    if nonempty(p.at("functionCall").at("name")) {
                        return Some(Content::Tool);
                    }
                }
            }
            None
        }
        _ => None,
    }
}
/// Only copy bounded semantic flags, never a DOM or content, out of the TLS tape.
#[derive(Debug, PartialEq)]
struct Semantic {
    content: Option<Content>,
    scope_known: Option<bool>,
    mixed: bool,
}
fn semantic(protocol: &str, v: Ref<'_>) -> Semantic {
    if protocol == "openai"
        && let Some(observed) = openai_semantic(v)
    {
        return observed;
    }
    legacy_semantic(protocol, v)
}
// Scan common OpenAI fields once, rather than repeatedly walking the root and
// delta tape for every optional field. Unusual cross-protocol extensions use
// the general observer, including its conservative mixed-scope checks.
fn openai_semantic(v: Ref<'_>) -> Option<Semantic> {
    let mut choices = None;
    let mut usage = None;
    let mut error = false;
    for (key, value) in v.as_object()?.iter() {
        match key {
            "choices" => choices = value.as_array(),
            "usage" => usage = Some(value),
            "error" => error = true,
            "delta" | "type" | "response" | "usageMetadata" | "candidates" | "item"
            | "content_block" => return None,
            _ => {}
        }
    }
    let details = usage.and_then(|u| u.at("completion_tokens_details").get("reasoning_tokens"));
    let mut observed = Semantic {
        content: None,
        scope_known: details.map(|d| d.as_u64() == Some(0)),
        mixed: details.is_some_and(|d| d.as_u64().is_some_and(|n| n > 0)),
    };
    if let Some(choices) = choices {
        observed.mixed |= choices.len() > 1;
        for choice in choices {
            let mut text = false;
            let mut tool = false;
            if let Some(delta) = choice.at("delta").as_object() {
                // Last duplicate wins, matching Ref::get and compatibility DOM.
                let mut content = false;
                let mut refusal = false;
                for (key, value) in delta.iter() {
                    match key {
                        "content" => content = nonempty(value),
                        "refusal" => refusal = nonempty(value),
                        "reasoning_content" | "reasoning" | "reasoning_details" | "audio" => {
                            observed.mixed = true
                        }
                        "tool_calls" => {
                            tool = value.as_array().is_some_and(|calls| {
                                calls.iter().any(|t| {
                                    let f = t.at("function");
                                    nonempty(f.at("name")) || nonempty(f.at("arguments"))
                                })
                            })
                        }
                        _ => {}
                    }
                }
                text = content || refusal;
            }
            observed.mixed |= tool;
            if !error && observed.content.is_none() {
                observed.content = if text {
                    Some(Content::Text)
                } else if tool {
                    Some(Content::Tool)
                } else {
                    None
                };
            }
        }
    }
    Some(observed)
}
fn legacy_semantic(protocol: &str, v: Ref<'_>) -> Semantic {
    let details = v
        .at("usage")
        .at("completion_tokens_details")
        .get("reasoning_tokens")
        .or_else(|| {
            v.at("response")
                .at("usage")
                .at("output_tokens_details")
                .get("reasoning_tokens")
        })
        .or_else(|| v.at("usageMetadata").get("thoughtsTokenCount"));
    let mut mixed = details.is_some_and(|d| d.as_u64().is_some_and(|n| n > 0));
    let scope_known = details
        .map(|d| d.as_u64() == Some(0))
        .or_else(|| (protocol == "anthropic").then_some(true));
    let delta = v.at("delta");
    let typ = v.at("type").as_str().unwrap_or("");
    mixed |= matches!(
        delta.at("type").as_str(),
        Some("thinking_delta" | "signature_delta")
    ) || typ.contains("reasoning")
        || matches!(
            v.at("content_block").at("type").as_str(),
            Some("thinking" | "redacted_thinking")
        )
        || v.at("item").at("type") == "reasoning";
    if let Some(choices) = v.at("choices").as_array() {
        mixed |= choices.len() > 1;
        for c in choices {
            let d = c.at("delta");
            mixed |= d.get("reasoning_content").is_some()
                || d.get("reasoning").is_some()
                || d.get("reasoning_details").is_some()
                || d.get("audio").is_some()
                || d.at("tool_calls").as_array().is_some_and(|a| {
                    a.iter().any(|t| {
                        nonempty(t.at("function").at("name"))
                            || nonempty(t.at("function").at("arguments"))
                    })
                });
        }
    }
    if let Some(candidates) = v.at("candidates").as_array() {
        mixed |= candidates.len() > 1;
        for c in candidates {
            for p in c.at("content").at("parts").as_array().into_iter().flatten() {
                mixed |= p.at("thought").as_bool() == Some(true)
                    || p.get("inlineData").is_some()
                    || p.get("fileData").is_some()
                    || nonempty(p.at("functionCall").at("name"));
            }
        }
    }
    let content = content(protocol, v);
    mixed |= content == Some(Content::Tool);
    Semantic {
        content,
        scope_known,
        mixed,
    }
}
const DOWNSTREAM_EVENT_LIMIT: usize = 1024 * 1024;
fn supported(p: &str) -> bool {
    matches!(p, "openai" | "openai-responses" | "anthropic" | "gemini")
}
// Only these fixed wire names are used by the semantic observer. Unknown
// adapters remain unsupported; don't allocate their names on every request/call.
fn observation_protocol(protocol: &str) -> &'static str {
    match protocol {
        "openai" => "openai",
        "openai-responses" => "openai-responses",
        "anthropic" => "anthropic",
        "gemini" => "gemini",
        _ => "",
    }
}
fn worker_route(route: &Arc<str>) -> Arc<str> {
    thread_local! {
        static ROUTES: std::cell::RefCell<Vec<Arc<str>>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    ROUTES.with(|routes| {
        let mut routes = routes.borrow_mut();
        if let Some(found) = routes.iter().find(|r| r.as_ref() == route.as_ref()) {
            return found.clone();
        }
        let detached: Arc<str> = Arc::from(route.as_ref());
        if routes.len() < 64 {
            routes.push(detached.clone());
        }
        detached
    })
}
fn route_attrs(route: &Arc<str>) -> [KeyValue; 1] {
    [KeyValue::new("route", route.clone())]
}
fn outcome_attrs(route: &Arc<str>, stream: bool, outcome: &'static str) -> [KeyValue; 3] {
    [
        KeyValue::new("route", route.clone()),
        KeyValue::new("stream", stream),
        KeyValue::new("outcome", outcome),
    ]
}
fn measurement(
    runtime: &Runtime,
    name: C,
    route: &Arc<str>,
    scope: &'static str,
    result: &'static str,
) {
    if let Some(m) = &runtime.instruments {
        m.add(
            name,
            1,
            &[
                KeyValue::new("route", route.clone()),
                KeyValue::new("scope", scope),
                KeyValue::new("result", result),
            ],
        );
    }
}
fn context_trace(s: &SpanContext, parent: Option<[u8; 8]>) -> Option<TraceContext> {
    s.is_valid().then(|| TraceContext {
        trace_id: s.trace_id().to_bytes(),
        span_id: s.span_id().to_bytes(),
        parent_span_id: parent,
        sampled: s.is_sampled(),
    })
}
// Raw identity is immutable and allocation-free. Carrier Context allocation is
// deferred until a sampled span (or sampled internal task) actually needs it.
fn span_context(trace: Option<TraceContext>) -> SpanContext {
    trace.map_or_else(SpanContext::empty_context, |t| {
        SpanContext::new(
            TraceId::from_bytes(t.trace_id),
            SpanId::from_bytes(t.span_id),
            if t.sampled {
                TraceFlags::SAMPLED
            } else {
                TraceFlags::default()
            },
            false,
            TraceState::default(),
        )
    })
}
fn parent_context(parent: SpanContext) -> Context {
    if parent.is_valid() {
        Context::new().with_remote_span_context(parent)
    } else {
        Context::new()
    }
}
fn set_error(cx: &Context, kind: &'static str) {
    cx.span().set_status(Status::error(kind));
    cx.span().set_attribute(KeyValue::new("error.type", kind));
}
#[derive(Clone)]
pub(crate) struct RequestObservation {
    inner: Arc<RequestShared>,
    pub(crate) mailbox: Option<Arc<super::deferred::Mailbox>>,
}
struct RequestShared {
    trace: Option<TraceContext>,
    state: Mutex<RequestState>,
    timing: RequestTiming,
    current_call: Mutex<Option<Attempt>>,
}
#[derive(Default)]
struct RequestTiming {
    mailbox: Weak<super::deferred::Mailbox>,
    has_usage: AtomicBool,
    json_usage: AtomicBool,
    ended: OnceLock<Instant>,
    downstream_done: AtomicBool,
    transparent_delivery: AtomicBool,
}
impl Drop for RequestTiming {
    fn drop(&mut self) {
        if let Some(task) = self.mailbox.upgrade() {
            task.finish(|| {});
        }
    }
}
type PendingSpan = Box<dyn FnOnce() -> Context + Send>;
struct RequestState {
    pending_span: Option<PendingSpan>,
    runtime: Arc<Runtime>,
    context: Context,
    route: Arc<str>,
    start: Instant,
    wall: SystemTime,
    stream: bool,
    first_downstream: Option<Content>,
    first_downstream_at: Option<Duration>,
    current: Option<Attempt>,
    calls: usize,
    multiple: bool,
    finished: bool,
    first_dispatch: bool,
    pre_dispatch: Option<f64>,
    upgraded: bool,
    protocol: &'static str,
    downstream_probe: Option<crate::sse::Decoder>,
    downstream_error: bool,
    deferred_usage: Option<DeferredUsage>,
}
struct DeferredUsage {
    adapter: Arc<dyn crate::protocol::ProtocolAdapter>,
    text_delta_has_no_usage: bool,
    decoder: Option<crate::sse::Decoder>,
    record: BillingRecord,
    complete: bool,
    error: Option<&'static str>,
    // JSON is bounded by the existing max_response_bytes limit.
    json: JsonInput,
    retained: Option<super::deferred::Retained>,
}
impl DeferredUsage {
    // false means the temporary fragmented parse buffer exceeded admission.
    fn apply(self, report: &mut RequestReport, source_complete: bool) -> bool {
        self.apply_with_inline(report, source_complete, None)
    }
    fn apply_with_inline(
        self,
        report: &mut RequestReport,
        source_complete: bool,
        inline: Option<&[u8]>,
    ) -> bool {
        let mut usage = self;
        if source_complete
            && usage.error.is_none()
            && let Some(decoder) = &mut usage.decoder
            && decoder.finish().is_err()
        {
            usage.error = Some("invalid_optional_sse");
        }
        if usage.decoder.is_none() && usage.error.is_none() {
            // A fragmented response temporarily needs both the shared fragments
            // and the joined parse input; hold credit until parsing completes.
            if !usage.json.rest.is_empty()
                && !usage
                    .retained
                    .as_mut()
                    .is_some_and(|credit| credit.grow(usage.json.len))
            {
                report.usage_complete = false;
                report.error = Some("observation_overflow");
                return false;
            }
            let joined;
            let json = if let Some(inline) = inline {
                inline
            } else {
                joined = usage.json.finish();
                &joined
            };
            match usage.adapter.observe_usage(&mut usage.record, json) {
                Ok(()) => usage.complete = true,
                Err(_) => usage.error = Some("invalid_optional_usage"),
            }
        }
        report.input_tokens = usage.record.input_tokens;
        report.output_tokens = usage.record.output_tokens;
        report.cached_input_tokens = usage.record.cached_input_tokens;
        report.cache_creation_input_tokens = usage.record.cache_creation_input_tokens;
        report.usage_complete = usage.complete
            && report.input_tokens.is_some()
            && report.output_tokens.is_some()
            && (source_complete || report.phase == "completed" || report.usage_complete);
        if let Some(error) = usage.error {
            report.error = Some(error);
            report.usage_complete = false;
        }
        true
    }
}
/// One-frame JSON borrows the transport allocation. Only fragmented responses
/// need concatenation, and that copy is made at finalization on the worker.
#[derive(Default)]
struct JsonInput {
    first: Option<bytes::Bytes>,
    rest: Vec<bytes::Bytes>,
    len: usize,
    limit: usize,
}
impl JsonInput {
    fn push(&mut self, bytes: &bytes::Bytes) -> bool {
        if bytes.len() > self.limit.saturating_sub(self.len) {
            return false;
        }
        self.len += bytes.len();
        if self.first.is_none() {
            self.first = Some(bytes.clone());
        } else {
            self.rest.push(bytes.clone());
        }
        true
    }
    fn finish(self) -> bytes::Bytes {
        let first = self.first.unwrap_or_default();
        if self.rest.is_empty() {
            return first;
        }
        let mut joined = bytes::BytesMut::with_capacity(self.len);
        joined.extend_from_slice(&first);
        for part in self.rest {
            joined.extend_from_slice(&part);
        }
        joined.freeze()
    }
}
impl RequestObservation {
    pub fn new(
        runtime: Arc<Runtime>,
        route: Arc<str>,
        method: &http::Method,
        headers: &http::HeaderMap,
        id: u64,
        protocol: &str,
    ) -> Self {
        let mailbox = runtime.deferred.register();
        owned::Seed::new(runtime, route, method, headers, id, protocol, None).into_shared(mailbox)
    }
    pub fn trace(&self) -> Option<TraceContext> {
        self.inner.trace
    }
    pub fn stream(&self, stream: bool) {
        self.inner.state.lock().stream = stream;
    }
    pub fn multiple(&self) {
        self.inner.state.lock().multiple = true;
    }
    pub fn begin(
        &self,
        method: &http::Method,
        url: &reqwest::Url,
        protocol: &str,
        stream: bool,
        max_event: usize,
    ) -> Attempt {
        let previous = self.inner.state.lock().current.take();
        if let Some(previous) = previous {
            previous.finish();
        }
        let mut s = self.inner.state.lock();
        s.stream |= stream;
        if !s.first_dispatch {
            s.pre_dispatch = Some(s.start.elapsed().as_secs_f64());
        }
        s.first_dispatch = true;
        s.calls += 1;
        let parent = if s.context.span().span_context().is_valid() {
            s.context.span().span_context().clone()
        } else {
            span_context(self.inner.trace)
        };
        let identity = if s.runtime.tracer.is_some() {
            super::identity::carrier(
                &parent,
                s.runtime.config.traces.sample_ratio.unwrap_or(0.1),
                SpanKind::Client,
            )
        } else {
            SpanContext::empty_context()
        };
        let trace = context_trace(&identity, None);
        let wall = if identity.is_sampled() {
            SystemTime::now()
        } else {
            SystemTime::UNIX_EPOCH
        };
        let pending_span = s
            .runtime
            .tracer
            .as_ref()
            .filter(|_| identity.is_sampled())
            .map(|tracer| {
                let tracer = tracer.clone();
                let method = method.clone();
                let host = url.host_str().unwrap_or_default().to_owned();
                let port = url.port_or_known_default().unwrap_or(0);
                Box::new(move || {
                    let mut builder = tracer.span_builder(format!("{} upstream", method.as_str()));
                    builder.span_kind = Some(SpanKind::Client);
                    builder.start_time = Some(wall);
                    let actual = super::identity::build(
                        &tracer,
                        builder,
                        &parent_context(parent),
                        &identity,
                    );
                    if actual.span().is_recording() {
                        actual.span().set_attributes([
                            KeyValue::new("http.request.method", method.as_str().to_owned()),
                            KeyValue::new("server.address", host),
                            KeyValue::new("server.port", i64::from(port)),
                        ]);
                    }
                    actual
                }) as PendingSpan
            });
        let observe = s.runtime.config.performance.ttft_mode == TtftMode::ObserveStream
            && stream
            && supported(protocol);
        let attempt = Attempt {
            trace,
            stream,
            mailbox: self.mailbox.clone(),
            inner: Arc::new(CallShared {
                control: CallControl::default(),
                state: Mutex::new(CallState {
                    pending_span,
                    runtime: s.runtime.clone(),
                    context: Context::new(),
                    route: s.route.clone(),
                    protocol: observation_protocol(protocol),
                    stream,
                    start: Instant::now(),
                    wall,
                    status: 0,
                    ended: None,
                    completed: false,
                    finished: false,
                    failed: false,
                    first_byte: None,
                    first_content: None,
                    last_content: None,
                    batches: 0,
                    mixed: false,
                    scope_known: false,
                    observer_error: false,
                    usage: None,
                    probe: observe.then(|| crate::sse::Decoder::new(max_event.min(1024 * 1024))),
                    decoder_seen: false,
                    batch_time: None,
                }),
            }),
        };
        s.current = Some(attempt.clone());
        *self.inner.current_call.lock() = Some(attempt.clone());
        drop(s);
        attempt
    }
    pub fn current(&self) -> Option<Attempt> {
        self.inner.current_call.lock().clone()
    }
    pub(crate) fn defer_usage(
        &self,
        adapter: Arc<dyn crate::protocol::ProtocolAdapter>,
        stream: bool,
        limit: usize,
        expected_json: usize,
    ) -> bool {
        let Some(task) = &self.mailbox else {
            return false;
        };
        let retained = if stream {
            None
        } else {
            let Some(credit) = task.retain(expected_json) else {
                return true;
            };
            Some(credit)
        };
        self.inner
            .timing
            .json_usage
            .store(!stream, Ordering::Release);
        self.inner.timing.has_usage.store(true, Ordering::Release);
        let text_delta_has_no_usage = adapter.text_delta_has_no_usage();
        self.inner.state.lock().deferred_usage = Some(DeferredUsage {
            adapter,
            text_delta_has_no_usage,
            decoder: stream.then(|| crate::sse::Decoder::new(limit)),
            record: BillingRecord::default(),
            complete: false,
            error: None,
            json: JsonInput {
                limit: expected_json.min(limit),
                ..Default::default()
            },
            retained,
        });
        true
    }
    pub(crate) fn usage_chunk(&self, chunk: &bytes::Bytes) {
        if !self.inner.timing.has_usage.load(Ordering::Acquire) {
            return;
        }
        let Some(task) = &self.mailbox else {
            return;
        };
        if self.inner.timing.json_usage.load(Ordering::Acquire) {
            // JSON needs no incremental observation. Keep a shared byte handle
            // in producer-owned state and use the already reserved terminal
            // handoff; no per-chunk closure/queue entry or payload copy.
            if !task.overflowed() {
                let mut s = self.inner.state.lock();
                if let Some(usage) = &mut s.deferred_usage
                    && usage.error.is_none()
                {
                    if usage.json.first.is_some()
                        && usage.json.rest.len() == usage.json.rest.capacity()
                    {
                        let extra = usage.json.rest.capacity().max(4);
                        if !usage.retained.as_mut().is_some_and(|credit| {
                            credit.grow(extra * std::mem::size_of::<bytes::Bytes>())
                        }) {
                            task.invalidate();
                            return;
                        }
                        usage.json.rest.reserve_exact(extra);
                    }
                    if !usage.json.push(chunk) {
                        usage.error = Some("invalid_optional_usage");
                    }
                }
            }
            return;
        }
        let _ = self.stream_chunk(chunk, self.current().as_ref(), false, 0);
    }
    // Only the engine's unmodified, directly yielded SSE branch can delegate.
    // Other bodies keep the frame-level observer, including policy/codec output.
    pub(crate) fn delegate_transparent_delivery(&self, upstream: &str, limit: usize) -> bool {
        let s = self.inner.state.lock();
        let enabled = s.stream
            && supported(s.protocol)
            && s.protocol == upstream
            && s.runtime.config.performance.ttft_mode != TtftMode::Off
            && limit == DOWNSTREAM_EVENT_LIMIT;
        self.inner
            .timing
            .transparent_delivery
            .store(enabled, Ordering::Release);
        enabled
    }
    /// In transparent forwarding this is called immediately before yielding
    /// the actual output frame, with no await, buffer or filter in between.
    pub(crate) fn stream_chunk<'a>(
        &'a self,
        chunk: &bytes::Bytes,
        call: Option<&Attempt>,
        delivered: bool,
        wait_ms: u64,
    ) -> Option<PendingStreamCredit<'a>> {
        let task = self.mailbox.as_ref()?;
        task.reap_on_producer();
        if task.overflowed() || chunk.is_empty() {
            return None;
        }
        let at = call
            .and_then(|c| *c.inner.control.batch_at.lock())
            .unwrap_or_else(Instant::now);
        let delivered_at = (delivered
            && !self.inner.timing.downstream_done.load(Ordering::Acquire))
        .then(Instant::now);
        let mut work = Some(StreamWork::Usage(UsageInput {
            request: self.clone(),
            call: call.map(|attempt| attempt.inner.clone()),
            data: chunk.clone(),
            at,
            delivered_at,
        }));
        let budget = task.try_stream(&mut work, false).err()?;
        if wait_ms == 0 || !task.can_fit_stream(chunk.len()) {
            task.stream_overflow(budget);
            return None;
        }
        let Some(wait) = task.stream_wait() else {
            task.stream_overflow(budget);
            return None;
        };
        Some(PendingStreamCredit {
            task,
            wait,
            work,
            wait_ms,
        })
    }
    fn stream_usage_at(
        &self,
        call: Option<&CallShared>,
        chunk: &bytes::Bytes,
        at: Instant,
        delivered_at: Option<Instant>,
    ) {
        let mut s = self.inner.state.lock();
        let Some(usage) = &mut s.deferred_usage else {
            return;
        };
        if usage.error == Some("invalid_optional_sse") {
            return;
        }
        // The producer chooses before polling upstream. A fragment carries
        // its original times regardless of whether it gets its own job.
        let use_decoder = call.is_some_and(|c| c.control.existing_decoder.load(Ordering::Acquire));
        let mut state = call.map(|c| c.state.lock());
        if let (Some(call), Some(state)) = (call, &mut state) {
            state.status = call.control.status.load(Ordering::Acquire);
            if use_decoder {
                state.probe = None;
            }
            if !state.finished {
                state.record_bytes(at);
            }
        }
        let (first, invalid) = consume_usage_sse(usage, state.as_deref_mut(), use_decoder, chunk);
        drop(state);
        if let Some(delivered_at) = delivered_at
            && !self.inner.timing.downstream_done.load(Ordering::Acquire)
        {
            if let Some(kind) = first {
                drop(s);
                self.delivered(kind, delivered_at);
                self.inner
                    .timing
                    .downstream_done
                    .store(true, Ordering::Release);
            } else if invalid {
                s.downstream_error = true;
                self.inner
                    .timing
                    .downstream_done
                    .store(true, Ordering::Release);
            }
        }
    }
    pub(crate) fn apply_deferred_usage(&self, report: &mut RequestReport) {
        let mut s = self.inner.state.lock();
        if self.mailbox.as_ref().is_some_and(|task| task.overflowed()) {
            report.error.get_or_insert(
                self.mailbox
                    .as_ref()
                    .and_then(|t| t.failure_reason())
                    .unwrap_or("observation_overflow"),
            );
            s.downstream_error = true;
        }
        let source_complete = s.current.as_ref().is_some_and(|call| {
            call.inner
                .control
                .ended
                .get()
                .is_some_and(|(_, complete)| *complete)
                && call.inner.control.invalidated.get().is_none()
        });
        let Some(usage) = s.deferred_usage.take() else {
            return;
        };
        if self.mailbox.as_ref().is_some_and(|task| task.overflowed()) {
            report.usage_complete = false;
            report.error = self.mailbox.as_ref().and_then(|t| t.failure_reason());
            return;
        }
        if !usage.apply(report, source_complete) {
            s.downstream_error = true;
            if let Some(task) = &self.mailbox {
                task.invalidate();
            }
        }
    }
    pub(crate) fn admitted(&self) -> bool {
        self.mailbox.is_some()
    }
    #[cfg(test)]
    pub fn mark_end(&self) {
        self.mark_end_at(Instant::now());
    }
    pub(crate) fn mark_end_at(&self, at: Instant) {
        let _ = self.inner.timing.ended.set(at);
    }
    fn body_frame(&self, output: &crate::gateway::engine::body::Output) -> bool {
        if self
            .inner
            .timing
            .transparent_delivery
            .load(Ordering::Acquire)
            || self.inner.timing.downstream_done.load(Ordering::Acquire)
        {
            return true;
        }
        let at = Instant::now();
        if let Some(task) = &self.mailbox {
            task.stream(StreamWork::Downstream(
                self.clone(),
                output.telemetry_snapshot(),
                at,
            ));
            return false;
        }
        self.body_frame_at(&output.telemetry_snapshot(), at)
    }
    fn body_frame_at(&self, output: &crate::buffer::BufferChain, at: Instant) -> bool {
        let mut s = self.inner.state.lock();
        if s.finished
            || !s.stream
            || s.first_downstream.is_some()
            || s.runtime.config.performance.ttft_mode == TtftMode::Off
            || !supported(s.protocol)
        {
            return true;
        }
        let decoded = s
            .current
            .as_ref()
            .is_some_and(|c| c.inner.state.lock().decoder_seen);
        if s.runtime.config.performance.ttft_mode == TtftMode::ExistingDecoder && !decoded {
            return false;
        }
        if s.downstream_error {
            return true;
        }
        let protocol = s.protocol;
        let parser = s
            .downstream_probe
            .get_or_insert_with(|| crate::sse::Decoder::new(DOWNSTREAM_EVENT_LIMIT));
        let mut events = Vec::new();
        let mut detected = None;
        let mut error = false;
        'frames: for segment in output.segments() {
            for fragment in segment.chunks(4096) {
                if parser
                    .push_bytes_into(bytes::Bytes::copy_from_slice(fragment), &mut events)
                    .is_err()
                {
                    error = true;
                    break 'frames;
                }
                for event in events.drain(..) {
                    if event.data.is_empty() || event.data.as_ref() == b"[DONE]" {
                        continue;
                    }
                    match crate::json::with_slice(event.data.as_ref(), |v| Ok(content(protocol, v)))
                    {
                        Ok(found) => {
                            if let Some(kind) = found {
                                detected = Some(kind);
                                break 'frames;
                            }
                        }
                        Err(_) => {
                            error = true;
                            break 'frames;
                        }
                    }
                }
            }
        }
        if error {
            s.downstream_error = true;
            s.downstream_probe = None;
        }
        drop(s);
        if let Some(kind) = detected {
            self.delivered(kind, at);
        }
        detected.is_some() || error
    }
    fn delivered(&self, kind: Content, at: Instant) {
        if self.mailbox.as_ref().is_some_and(|task| task.overflowed()) {
            return;
        }
        let mut s = self.inner.state.lock();
        if s.finished
            || !s.stream
            || s.first_downstream.is_some()
            || s.runtime.config.performance.ttft_mode == TtftMode::Off
        {
            return;
        }
        record_downstream(&mut s, kind, at);
    }
    pub fn finish(&self, report: &RequestReport) {
        if self.mailbox.is_none() {
            return;
        }
        self.finish_terminal(report);
    }
    // Legacy shared observer terminal; owned JSON calls the same finalizers directly.
    pub(crate) fn finish_terminal(&self, report: &RequestReport) {
        let mut s = self.inner.state.lock();
        if s.finished {
            return;
        }
        s.finished = true;
        if let Some(init) = s.pending_span.take() {
            s.context = init();
        }
        let decoded = s
            .current
            .as_ref()
            .is_some_and(|c| c.inner.state.lock().decoder_seen);
        if let Some(call) = s.current.take() {
            if report.phase == "failed" {
                call.fail();
            }
            if !s.multiple {
                call.usage_values(
                    report.input_tokens,
                    report.output_tokens,
                    report.usage_complete,
                );
            }
            call.finish_at(Instant::now());
        }
        let ended = self
            .inner
            .timing
            .ended
            .get()
            .copied()
            .unwrap_or_else(Instant::now);
        finish_request(&mut s, report, ended, decoded);
    }
    pub fn speech_task(&self) -> Option<InternalTask> {
        self.mailbox.as_ref()?;
        let s = self.inner.state.lock();
        let tracer = s.runtime.tracer.as_ref()?;
        let parent = if s.context.span().span_context().is_valid() {
            s.context.clone()
        } else {
            let identity = span_context(self.inner.trace);
            if !identity.is_sampled() {
                return None;
            }
            parent_context(identity)
        };
        let mut builder = tracer.span_builder("restai.speech.task");
        builder.span_kind = Some(SpanKind::Internal);
        Some(InternalTask {
            context: Some(Context::new().with_span(tracer.build_with_context(builder, &parent))),
        })
    }
    pub fn websocket(&self) {
        self.websocket_at(SystemTime::now());
    }
    fn websocket_at(&self, at: SystemTime) {
        if self.mailbox.is_none() {
            return;
        }
        if let Some(task) = &self.mailbox
            && !task.is_current()
        {
            let this = self.clone();
            task.submit(0, move || this.websocket_at(at));
            return;
        }
        let mut s = self.inner.state.lock();
        if let Some(init) = s.pending_span.take() {
            s.context = init();
        }
        s.upgraded = true;
        s.context
            .span()
            .set_attribute(KeyValue::new("http.response.status_code", 101i64));
        s.context.span().end_with_timestamp(at);
        if let Some(t) = &s.runtime.tracer
            && s.context.span().span_context().is_sampled()
        {
            let mut b = t.span_builder("restai.websocket.session");
            b.span_kind = Some(SpanKind::Internal);
            b.start_time = Some(at);
            s.context = Context::new().with_span(t.build_with_context(b, &s.context));
        }
    }
}
// Both terminal paths use the same metric/span semantics. Owned JSON calls
// this with stack state, without constructing shared locks or pending closures.
fn record_downstream(s: &mut RequestState, kind: Content, at: Instant) {
    s.first_downstream = Some(kind);
    s.downstream_probe = None;
    let elapsed = at.saturating_duration_since(s.start).as_secs_f64();
    s.first_downstream_at = Some(Duration::from_secs_f64(elapsed));
    if let Some(m) = &s.runtime.instruments {
        m.record(
            H::Ttft,
            elapsed,
            &[
                KeyValue::new("route", s.route.clone()),
                KeyValue::new("content_kind", kind.name()),
            ],
        );
    }
}

/// Keep wire/usage/error semantics identical for per-frame and terminal work.
fn consume_usage_sse(
    usage: &mut DeferredUsage,
    mut state: Option<&mut CallState>,
    use_decoder: bool,
    chunk: &bytes::Bytes,
) -> (Option<Content>, bool) {
    let Some(decoder) = &mut usage.decoder else {
        return (None, false);
    };
    thread_local! {
        static EVENTS: std::cell::RefCell<Vec<crate::sse::IndexedEvent>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut first = None;
    let mut invalid = false;
    EVENTS.with(|events| {
        let mut events = events.borrow_mut();
        events.clear();
        for start in (0..chunk.len()).step_by(4096) {
            let fragment = chunk.slice(start..chunk.len().min(start + 4096));
            if decoder.push_indexed_into(&fragment, &mut events).is_err() {
                usage.error = Some("invalid_optional_sse");
                invalid = true;
                events.clear();
                if let Some(state) = &mut state {
                    state.observer_error = true;
                }
                break;
            }
            for event in events.drain(..) {
                let mut no_usage = false;
                if let Some(state) = &mut state
                    && (state.runtime.config.performance.ttft_mode == TtftMode::ExistingDecoder
                        || use_decoder)
                    && !state.finished
                {
                    state.decoder_seen = true;
                    let before = state.first_content;
                    no_usage = observe_event(state, event.data(&fragment));
                    if before.is_none() {
                        first = state.first_content.map(|(_, kind)| kind);
                    }
                    invalid |= state.observer_error;
                }
                if no_usage && usage.text_delta_has_no_usage {
                    continue;
                }
                match usage
                    .adapter
                    .observe_stream_usage(&mut usage.record, &event.into_event(&fragment))
                {
                    Ok(complete) => usage.complete |= complete,
                    Err(_) => usage.error = Some("invalid_optional_usage"),
                }
            }
        }
    });
    (first, invalid)
}

fn finish_request(s: &mut RequestState, report: &RequestReport, ended: Instant, decoded: bool) {
    let elapsed = ended.saturating_duration_since(s.start).as_secs_f64();
    let outcome = report.phase;
    let recording = s.context.span().is_recording();
    if recording {
        if let (Some(kind), Some(at)) = (s.first_downstream, s.first_downstream_at) {
            s.context
                .span()
                .set_attribute(KeyValue::new("restai.performance.ttft", at.as_secs_f64()));
            s.context.span().add_event_with_timestamp(
                "restai.first_downstream_content",
                s.wall + at,
                vec![
                    KeyValue::new("duration", at.as_secs_f64()),
                    KeyValue::new("content_kind", kind.name()),
                ],
            );
        }

        s.context
            .span()
            .set_attribute(KeyValue::new("restai.performance.duration", elapsed));
        s.context
            .span()
            .set_attribute(KeyValue::new("restai.outcome", outcome));
        if report.status != 0 && !s.upgraded {
            s.context.span().set_attribute(KeyValue::new(
                "http.response.status_code",
                i64::from(report.status),
            ));
        }
        if report.status >= 500
            || (outcome == "failed"
                && report.status < 400
                && !matches!(
                    report.error,
                    Some("invalid_optional_usage" | "invalid_optional_sse")
                ))
        {
            set_error(&s.context, report.error.unwrap_or("request_failure"));
        }
        s.context
            .span()
            .set_attribute(KeyValue::new("restai.stream", s.stream));
        s.context
            .span()
            .set_attribute(KeyValue::new("restai.byok", report.byok));
        s.context.span().set_attribute(KeyValue::new(
            "restai.usage.complete",
            report.usage_complete,
        ));
        if let Some(deployment) = report.deployment.as_deref().filter(|v| v.len() <= 256) {
            s.context
                .span()
                .set_attribute(KeyValue::new("restai.deployment", deployment.to_owned()));
        }
        if let Some(id) = report
            .upstream_request_id
            .as_deref()
            .filter(|v| v.len() <= 256)
        {
            s.context
                .span()
                .set_attribute(KeyValue::new("restai.upstream.request_id", id.to_owned()));
        }
        if let (Some(input), Some(output), true) = (
            report.input_tokens,
            report.output_tokens,
            report.usage_complete,
        ) {
            s.context.span().set_attribute(KeyValue::new(
                "restai.usage.input_tokens",
                input.min(i64::MAX as u64) as i64,
            ));
            s.context.span().set_attribute(KeyValue::new(
                "restai.usage.output_tokens",
                output.min(i64::MAX as u64) as i64,
            ));
            if s.runtime.config.performance.token_rates && elapsed > 0. {
                s.context.span().set_attribute(KeyValue::new(
                    "restai.performance.request_output_tps",
                    output as f64 / elapsed,
                ));
            }
        }
    }
    if let Some(m) = &s.runtime.instruments {
        let attrs = outcome_attrs(&s.route, s.stream, outcome);
        if let Some(elapsed) = s.pre_dispatch {
            m.record(H::PreUpstreamDuration, elapsed, &route_attrs(&s.route));
        }
        m.record(H::RequestDuration, elapsed, &attrs);
        let counts = [
            attrs[0].clone(),
            attrs[1].clone(),
            attrs[2].clone(),
            KeyValue::new(
                "status_class",
                match report.status / 100 {
                    1 => "1xx",
                    2 => "2xx",
                    3 => "3xx",
                    4 => "4xx",
                    5 => "5xx",
                    _ => "0xx",
                },
            ),
        ];
        m.add(C::Requests, 1, &counts);
        m.add(
            C::UpstreamBytes,
            report.upstream_bytes,
            &route_attrs(&s.route),
        );
        for (stage, value) in [
            ("upstream_headers", report.upstream_headers_micros),
            ("first_upstream_byte", report.first_upstream_byte_micros),
            ("first_content", report.first_content_micros),
        ] {
            if let Some(v) = value {
                m.record(
                    H::StageDuration,
                    v as f64 / 1e6,
                    &[
                        KeyValue::new("route", s.route.clone()),
                        KeyValue::new("stage", stage),
                    ],
                );
            }
        }
        if let (Some(i), Some(o), true) = (
            report.input_tokens,
            report.output_tokens,
            report.usage_complete,
        ) {
            for (kind, n) in [("input", i), ("output", o)] {
                let a = [
                    KeyValue::new("route", s.route.clone()),
                    KeyValue::new("type", kind),
                ];
                m.add(C::Tokens, n, &a);
                m.record(H::RequestTokens, n as f64, &a);
            }
            if s.runtime.config.performance.token_rates && elapsed > 0. {
                let rate = o as f64 / elapsed;
                m.record(H::RequestOutputTps, rate, &attrs);
            }
        } else {
            m.add(C::UsageUnknown, 1, &route_attrs(&s.route));
        }
    }
    let ttft = if !s.stream {
        "not_applicable"
    } else if s.runtime.config.performance.ttft_mode == TtftMode::Off {
        "disabled"
    } else if s.first_downstream.is_some() {
        "measured"
    } else if s.calls == 0 {
        "not_applicable"
    } else if s.downstream_error {
        "observation_error"
    } else if !supported(s.protocol)
        || (s.runtime.config.performance.ttft_mode == TtftMode::ExistingDecoder && !decoded)
    {
        "unsupported"
    } else {
        "no_content"
    };
    measurement(&s.runtime, C::TtftMeasurements, &s.route, "gateway", ttft);
    let rate = if !s.runtime.config.performance.token_rates {
        "disabled"
    } else if !report.usage_complete {
        "usage_unknown"
    } else if elapsed <= 0. {
        "invalid_duration"
    } else {
        "measured"
    };
    measurement(
        &s.runtime,
        C::TokenRateMeasurements,
        &s.route,
        "request",
        rate,
    );
    if recording {
        s.context
            .span()
            .end_with_timestamp(s.wall + Duration::from_secs_f64(elapsed));
    }
}

/// A bounded speech exchange span. Dropping an in-flight future is a terminal
/// cancellation too; no per-frame events or task identifiers are retained.
pub(crate) struct InternalTask {
    context: Option<Context>,
}
impl InternalTask {
    pub fn finish(mut self, complete: bool) {
        if let Some(context) = self.context.take() {
            context.span().set_attribute(KeyValue::new(
                "restai.outcome",
                if complete { "completed" } else { "failed" },
            ));
            if !complete {
                set_error(&context, "speech_task_failure");
            }
            context.span().end();
        }
    }
}
impl Drop for InternalTask {
    fn drop(&mut self) {
        if let Some(context) = self.context.take() {
            context
                .span()
                .set_attribute(KeyValue::new("restai.outcome", "cancelled"));
            set_error(&context, "speech_task_cancelled");
            context.span().end();
        }
    }
}
/// Own at most the one frame already polled by the forwarding body. Dropping
/// the body cancels this wait and cannot publish data after its terminal.
#[must_use]
pub(crate) struct PendingStreamCredit<'a> {
    task: &'a Arc<super::deferred::Mailbox>,
    wait: super::deferred::CreditWait<'a>,
    work: Option<StreamWork>,
    wait_ms: u64,
}
impl PendingStreamCredit<'_> {
    #[cold]
    pub(crate) async fn retry(mut self) {
        let deadline = tokio::time::sleep(Duration::from_millis(self.wait_ms));
        tokio::pin!(deadline);
        loop {
            // Subscribe before retrying. A release racing the retry is visible
            // either in the credits or in this notification (even if unpolled).
            let released = self.wait.notify().notified();
            if self.task.try_stream(&mut self.work, true).is_ok() {
                return;
            }
            tokio::select! {
                biased;
                _ = &mut deadline => {
                    // One final retry covers a release racing the deadline.
                    if let Err(reason) = self.task.try_stream(&mut self.work, true) {
                        self.task.stream_timeout(reason);
                    }
                    return;
                }
                _ = released => {}
            }
        }
    }
}
/// The usage fragment only shares the call facts it needs. It does not
/// clone an Attempt's propagation context or its additional mailbox handle.
pub(super) struct UsageInput {
    request: RequestObservation,
    call: Option<Arc<CallShared>>,
    data: bytes::Bytes,
    at: Instant,
    delivered_at: Option<Instant>,
}
impl UsageInput {
    pub(super) fn run(self) -> bytes::Bytes {
        self.request
            .stream_usage_at(self.call.as_deref(), &self.data, self.at, self.delivered_at);
        self.data
    }
}
/// Typed facts share bounded FIFO batches instead of allocating a closure for
/// every stream fragment. Original frame timestamps/batch boundaries survive.
pub(super) enum StreamWork {
    Upstream(Attempt, bytes::Bytes, Instant),
    Usage(UsageInput),
    Downstream(RequestObservation, crate::buffer::BufferChain, Instant),
    Event(Attempt, crate::sse::Event, Instant),
}
impl StreamWork {
    pub(super) fn refresh_delivery_time(&mut self) {
        if let Self::Usage(usage) = self
            && usage.delivered_at.is_some()
        {
            usage.delivered_at = Some(Instant::now());
        }
    }
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Upstream(_, b, _) => b.len(),
            Self::Usage(usage) => usage.data.len(),
            Self::Downstream(_, b, _) => b
                .byte_len()
                .saturating_add(b.len() * std::mem::size_of::<bytes::Bytes>()),
            Self::Event(_, e, _) => e
                .data
                .len()
                .saturating_add(e.event.as_ref().map_or(0, String::capacity))
                .saturating_add(e.id.as_ref().map_or(0, String::capacity))
                .saturating_add(e.comments.capacity() * std::mem::size_of::<String>())
                .saturating_add(e.comments.iter().map(String::capacity).sum::<usize>()),
        }
    }
    pub(super) fn run_preserving_usage_buffer(self) -> Option<bytes::Bytes> {
        if let Self::Usage(usage) = self {
            Some(usage.run())
        } else {
            self.run();
            None
        }
    }
    pub(super) fn run(self) {
        match self {
            Self::Upstream(call, b, at) => call.bytes_at(&b, at),
            Self::Usage(usage) => drop(usage.run()),
            Self::Downstream(request, b, at) => {
                if request.body_frame_at(&b, at) {
                    request
                        .inner
                        .timing
                        .downstream_done
                        .store(true, Ordering::Release);
                }
            }
            Self::Event(call, e, at) => {
                {
                    let mut s = call.inner.state.lock();
                    s.batch_time = Some(at.saturating_duration_since(s.start));
                }
                call.event(&e);
            }
        }
    }
}
#[derive(Clone)]
pub(crate) struct Attempt {
    inner: Arc<CallShared>,
    trace: Option<TraceContext>,
    stream: bool,
    mailbox: Option<Arc<super::deferred::Mailbox>>,
}
struct CallShared {
    state: Mutex<CallState>,
    control: CallControl,
}
#[derive(Default)]
struct CallControl {
    existing_decoder: AtomicBool,
    batch_at: Mutex<Option<Instant>>,
    first_byte: OnceLock<Instant>,
    status: AtomicU16,
    ended: OnceLock<(Instant, bool)>,
    invalidated: OnceLock<Instant>,
    failed: AtomicBool,
}
struct CallState {
    pending_span: Option<PendingSpan>,
    runtime: Arc<Runtime>,
    context: Context,
    route: Arc<str>,
    protocol: &'static str,
    stream: bool,
    start: Instant,
    wall: SystemTime,
    status: u16,
    ended: Option<Duration>,
    completed: bool,
    finished: bool,
    failed: bool,
    first_byte: Option<Duration>,
    first_content: Option<(Duration, Content)>,
    last_content: Option<Duration>,
    batches: usize,
    mixed: bool,
    scope_known: bool,
    observer_error: bool,
    usage: Option<(u64, u64)>,
    probe: Option<crate::sse::Decoder>,
    decoder_seen: bool,
    batch_time: Option<Duration>,
}
impl CallState {
    fn record_bytes(&mut self, at: Instant) {
        if self.stream
            && self.runtime.config.performance.ttft_mode != TtftMode::Off
            && (self.first_content.is_none() || self.runtime.config.performance.generation_rates)
        {
            self.batch_time = Some(at.saturating_duration_since(self.start));
        }
        if self.first_byte.is_none() {
            self.first_byte = Some(at.saturating_duration_since(self.start));
        }
    }
}
impl Attempt {
    pub fn trace(&self) -> Option<TraceContext> {
        self.trace
    }
    pub fn headers(&self, status: u16) {
        self.inner.control.status.store(status, Ordering::Release);
    }
    pub fn invalidate(&self) {
        let _ = self.inner.control.invalidated.set(Instant::now());
    }
    pub fn fail(&self) {
        self.inner.control.failed.store(true, Ordering::Release);
    }
    pub fn end(&self, complete: bool) {
        if self.inner.control.ended.get().is_none() {
            let _ = self.inner.control.ended.set((Instant::now(), complete));
        }
    }
    pub fn usage(&self, record: &BillingRecord, complete: bool) {
        self.usage_values(record.input_tokens, record.output_tokens, complete);
    }
    fn usage_values(&self, input: Option<u64>, output: Option<u64>, complete: bool) {
        if let Some(task) = &self.mailbox
            && !task.is_current()
        {
            let this = self.clone();
            task.submit(0, move || this.usage_values(input, output, complete));
            return;
        }
        let mut s = self.inner.state.lock();
        s.usage = if complete { input.zip(output) } else { None };
    }
    /// Called before polling any upstream bytes. The raw-byte producer and
    /// decoder event consumers both use this fact; no setup job is required.
    pub fn prefer_existing_decoder(&self) {
        self.inner
            .control
            .existing_decoder
            .store(true, Ordering::Release);
    }
    /// A promoted fixed-length stream already polled this chunk before it had
    /// an Attempt. Carry its producer time into the normal deferred observer.
    pub(crate) fn record_stream_arrival(&self, at: Instant) {
        if self.inner.control.first_byte.get().is_none() {
            let _ = self.inner.control.first_byte.set(at);
        }
        *self.inner.control.batch_at.lock() = Some(at);
    }
    pub fn bytes(&self, bytes: &bytes::Bytes) {
        if self.mailbox.is_none() {
            return;
        }
        if !self.stream {
            if !bytes.is_empty() && self.inner.control.first_byte.get().is_none() {
                let _ = self.inner.control.first_byte.set(Instant::now());
            }
            return;
        }
        let at = Instant::now();
        if !bytes.is_empty() && self.inner.control.first_byte.get().is_none() {
            let _ = self.inner.control.first_byte.set(at);
        }
        if self.inner.control.existing_decoder.load(Ordering::Acquire) {
            *self.inner.control.batch_at.lock() = Some(at);
            return;
        }
        if let Some(task) = &self.mailbox
            && !task.is_current()
        {
            task.stream(StreamWork::Upstream(self.clone(), bytes.clone(), at));
            return;
        }
        self.bytes_at(bytes, at);
    }
    fn bytes_at(&self, bytes: &bytes::Bytes, at: Instant) {
        let mut s = self.inner.state.lock();
        s.status = self.inner.control.status.load(Ordering::Acquire);
        if s.finished {
            return;
        }
        if !bytes.is_empty() {
            s.record_bytes(at);
        }
        if s.probe.is_some() {
            let mut events = Vec::new();
            for start in (0..bytes.len()).step_by(4096) {
                if s.probe
                    .as_mut()
                    .expect("probe")
                    .push_bytes_into(
                        bytes.slice(start..bytes.len().min(start + 4096)),
                        &mut events,
                    )
                    .is_err()
                {
                    s.observer_error = true;
                    s.probe = None;
                    break;
                }
                for event in events.drain(..) {
                    observe_event(&mut s, &event.data);
                }
                if s.first_content.is_some() && !s.runtime.config.performance.generation_rates {
                    s.probe = None;
                    break;
                }
            }
        }
    }
    pub fn event(&self, event: &crate::sse::Event) {
        if self.mailbox.is_none() {
            return;
        }
        if let Some(task) = &self.mailbox
            && !task.is_current()
        {
            let at = (*self.inner.control.batch_at.lock()).unwrap_or_else(Instant::now);
            task.stream(StreamWork::Event(self.clone(), event.clone(), at));
            return;
        }
        let mut s = self.inner.state.lock();
        s.status = self.inner.control.status.load(Ordering::Acquire);
        let use_decoder = self.inner.control.existing_decoder.load(Ordering::Acquire);
        if (s.runtime.config.performance.ttft_mode == TtftMode::ExistingDecoder || use_decoder)
            && !s.finished
        {
            if use_decoder {
                s.probe = None;
            }
            s.decoder_seen = true;
            observe_event(&mut s, &event.data);
        }
    }
    pub fn finish(&self) {
        if self.mailbox.is_none() {
            return;
        }
        let at = Instant::now();
        if let Some(task) = &self.mailbox
            && !task.is_current()
        {
            let this = self.clone();
            task.submit(0, move || this.finish_at(at));
            return;
        }
        self.finish_at(at);
    }
    fn finish_at(&self, at: Instant) {
        let mut s = self.inner.state.lock();
        if s.finished {
            return;
        }
        s.finished = true;
        s.status = self.inner.control.status.load(Ordering::Acquire);
        if let Some(&first_byte) = self.inner.control.first_byte.get() {
            s.first_byte = Some(first_byte.saturating_duration_since(s.start));
        }
        if let Some(&(ended, complete)) = self.inner.control.ended.get() {
            s.ended = Some(ended.saturating_duration_since(s.start));
            s.completed = complete;
        }
        if let Some(&invalidated) = self.inner.control.invalidated.get() {
            s.ended = Some(invalidated.saturating_duration_since(s.start));
            s.completed = false;
            s.failed = true;
        }
        if self.inner.control.failed.load(Ordering::Acquire) && !s.completed {
            s.failed = true;
        }
        if self.mailbox.as_ref().is_some_and(|task| task.overflowed()) {
            s.observer_error = true;
            s.usage = None;
        }

        finish_call(&mut s, at);
    }
}
fn finish_call(s: &mut CallState, at: Instant) {
    if let Some(init) = s.pending_span.take() {
        s.context = init();
    }
    let duration = s
        .ended
        .unwrap_or_else(|| at.saturating_duration_since(s.start))
        .as_secs_f64();
    let outcome = if s.status >= 400 || s.failed {
        "failed"
    } else if s.completed {
        "completed"
    } else {
        "cancelled"
    };
    let recording = s.context.span().is_recording();
    if recording {
        if let Some((at, kind)) = s.first_content {
            s.context.span().set_attribute(KeyValue::new(
                "restai.performance.upstream_ttft",
                at.as_secs_f64(),
            ));
            s.context.span().add_event_with_timestamp(
                "restai.first_content",
                s.wall + at,
                vec![
                    KeyValue::new("duration", at.as_secs_f64()),
                    KeyValue::new("content_kind", kind.name()),
                ],
            );
        }

        if s.status != 0 {
            s.context.span().set_attribute(KeyValue::new(
                "http.response.status_code",
                i64::from(s.status),
            ));
        }
        if let Some(first_byte) = s.first_byte {
            s.context.span().set_attribute(KeyValue::new(
                "restai.performance.upstream_ttfb",
                first_byte.as_secs_f64(),
            ));
        }
        if let Some((input, output)) = s.usage {
            s.context.span().set_attribute(KeyValue::new(
                "restai.usage.input_tokens",
                input.min(i64::MAX as u64) as i64,
            ));
            s.context.span().set_attribute(KeyValue::new(
                "restai.usage.output_tokens",
                output.min(i64::MAX as u64) as i64,
            ));
            if s.runtime.config.performance.token_rates && duration > 0. {
                s.context.span().set_attribute(KeyValue::new(
                    "restai.performance.upstream_output_tps",
                    output as f64 / duration,
                ));
            }
        }
        if s.status >= 400 {
            set_error(&s.context, "upstream_http");
        } else if s.failed {
            set_error(&s.context, "upstream_transport_or_stream");
        }
        s.context.span().set_attribute(KeyValue::new(
            "restai.performance.upstream_duration",
            duration,
        ));
    }
    if let Some(m) = &s.runtime.instruments {
        let attrs = outcome_attrs(&s.route, s.stream, outcome);
        m.record(H::UpstreamDuration, duration, &attrs);
        if let Some(v) = s.first_byte {
            m.record(H::UpstreamTtfb, v.as_secs_f64(), &route_attrs(&s.route));
        }
        if let Some((i, o)) = s.usage {
            for (kind, n) in [("input", i), ("output", o)] {
                m.add(
                    C::UpstreamTokens,
                    n,
                    &[
                        KeyValue::new("route", s.route.clone()),
                        KeyValue::new("type", kind),
                    ],
                );
            }
            if s.runtime.config.performance.token_rates && duration > 0. {
                let rate = o as f64 / duration;
                m.record(H::UpstreamOutputTps, rate, &attrs);
            }
        }
    }
    let ttft = if !s.stream {
        "not_applicable"
    } else if s.runtime.config.performance.ttft_mode == TtftMode::Off {
        "disabled"
    } else if !supported(s.protocol)
        || (s.runtime.config.performance.ttft_mode == TtftMode::ExistingDecoder && !s.decoder_seen)
    {
        "unsupported"
    } else if s.first_content.is_some() {
        "measured"
    } else if s.observer_error {
        "observation_error"
    } else {
        "no_content"
    };
    measurement(&s.runtime, C::TtftMeasurements, &s.route, "upstream", ttft);
    let rate = if !s.runtime.config.performance.token_rates {
        "disabled"
    } else if s.usage.is_none() {
        "usage_unknown"
    } else if duration <= 0. {
        "invalid_duration"
    } else {
        "measured"
    };
    measurement(
        &s.runtime,
        C::TokenRateMeasurements,
        &s.route,
        "upstream",
        rate,
    );
    let generation = if !s.runtime.config.performance.generation_rates {
        "disabled"
    } else if !s.stream {
        "not_applicable"
    } else if s.observer_error {
        "observation_error"
    } else if s.usage.is_none() {
        "usage_unknown"
    } else if s.mixed || !s.scope_known {
        "unsupported"
    } else if !s.completed {
        "incomplete"
    } else if s.batches < 2 || s.usage.is_some_and(|(_, o)| o <= 1) {
        "insufficient_samples"
    } else if let (Some((first, Content::Text)), Some(last), Some((_, n))) =
        (s.first_content, s.last_content, s.usage)
    {
        let d = last.saturating_sub(first).as_secs_f64();
        if d > 0. {
            let tps = (n - 1) as f64 / d;
            let tpot = d / (n - 1) as f64;
            if let Some(m) = &s.runtime.instruments {
                m.record(H::GenerationTps, tps, &route_attrs(&s.route));
                m.record(H::GenerationTpot, tpot, &route_attrs(&s.route));
            }
            if recording {
                s.context.span().set_attribute(KeyValue::new(
                    "restai.performance.generation_tps_estimate",
                    tps,
                ));
                s.context
                    .span()
                    .set_attribute(KeyValue::new("restai.performance.tpot_estimate", tpot));
            }
            "measured"
        } else {
            "invalid_duration"
        }
    } else {
        "insufficient_samples"
    };
    measurement(
        &s.runtime,
        C::TokenRateMeasurements,
        &s.route,
        "generation",
        generation,
    );
    if recording {
        s.context
            .span()
            .end_with_timestamp(s.wall + Duration::from_secs_f64(duration));
    }
}

// true is a complete, validated canonical text event with no usage fields.
fn observe_event(s: &mut CallState, data: &[u8]) -> bool {
    if s.first_content.is_some() && !s.runtime.config.performance.generation_rates {
        return false;
    }
    if !s.stream || s.status >= 400 || s.runtime.config.performance.ttft_mode == TtftMode::Off {
        return false;
    }
    if data.is_empty() || data == b"[DONE]" {
        return false;
    }
    if data.len() > 1024 * 1024 {
        s.observer_error = true;
        return false;
    }
    thread_local! {
        static TEXT: std::cell::RefCell<crate::json::raw::TextDeltaCache> = std::cell::RefCell::new(Default::default());
    }
    let mut no_usage = false;
    let observed = if s.protocol == "openai"
        && let Some(text) = TEXT.with(|cache| cache.borrow_mut().observe(data))
    {
        no_usage = true;
        Semantic {
            content: text.then_some(Content::Text),
            scope_known: None,
            mixed: false,
        }
    } else {
        let Ok(observed) = crate::json::with_slice(data, |v| {
            Ok(if s.runtime.config.performance.generation_rates {
                semantic(s.protocol, v)
            } else {
                Semantic {
                    content: content(s.protocol, v),
                    scope_known: None,
                    mixed: false,
                }
            })
        }) else {
            s.observer_error = true;
            return false;
        };
        observed
    };
    if let Some(known) = observed.scope_known {
        s.scope_known = known;
    }
    s.mixed |= observed.mixed;
    let Some(kind) = observed.content else {
        return no_usage;
    };
    let now = s.batch_time.unwrap_or_else(|| s.start.elapsed());
    if s.first_content.is_none() {
        s.first_content = Some((now, kind));
        if let Some(m) = &s.runtime.instruments {
            m.record(
                H::UpstreamTtft,
                now.as_secs_f64(),
                &[
                    KeyValue::new("route", s.route.clone()),
                    KeyValue::new("content_kind", kind.name()),
                ],
            );
        }
    }
    if s.runtime.config.performance.generation_rates {
        if s.last_content != Some(now) {
            s.batches += 1;
        }
        s.last_content = Some(now);
    }
    no_usage
}

pub(crate) fn observe_body(
    body: crate::gateway::engine::body::WireBody,
    request: RequestObservation,
) -> crate::gateway::engine::body::WireBody {
    use http_body_util::BodyExt;
    if request.mailbox.is_none() {
        return body;
    }
    {
        let s = request.inner.state.lock();
        if !s.stream
            || s.runtime.config.performance.ttft_mode == TtftMode::Off
            || !supported(s.protocol)
        {
            return body;
        }
    }
    struct Observed {
        body: crate::gateway::engine::body::WireBody,
        request: Option<RequestObservation>,
    }
    impl http_body::Body for Observed {
        type Data = crate::gateway::engine::body::Output;
        type Error = crate::Error;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            let next = std::pin::Pin::new(&mut self.body).poll_frame(cx);
            if let std::task::Poll::Ready(Some(Ok(frame))) = &next
                && let Some(data) = frame.data_ref()
                && self
                    .request
                    .as_ref()
                    .is_some_and(|request| request.body_frame(data))
            {
                self.request = None;
            }
            next
        }
        fn is_end_stream(&self) -> bool {
            self.body.is_end_stream()
        }
        fn size_hint(&self) -> http_body::SizeHint {
            self.body.size_hint()
        }
    }
    Observed {
        body,
        request: Some(request),
    }
    .boxed_unsync()
    .into()
}

/// Discovery and early rejections have no Lifecycle. Retain their observation
/// until the response Body is consumed/dropped, rather than ending at headers.
pub(crate) fn hold_report(
    response: http::Response<crate::gateway::engine::body::WireBody>,
    observation: &mut Option<super::super::Observation>,
) -> http::Response<crate::gateway::engine::body::WireBody> {
    use http_body_util::BodyExt;
    if observation
        .as_ref()
        .is_none_or(|o| o.otel.is_none() && o.owned.is_none())
    {
        return response;
    }
    struct ReportBody {
        body: crate::gateway::engine::body::WireBody,
        report: Option<super::super::Observation>,
        terminal: bool,
    }
    impl Drop for ReportBody {
        fn drop(&mut self) {
            if !self.terminal
                && let Some(o) = &mut self.report
                && o.report.phase == "completed"
            {
                o.report.phase = "cancelled";
            }
        }
    }
    impl http_body::Body for ReportBody {
        type Data = crate::gateway::engine::body::Output;
        type Error = crate::Error;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            let next = std::pin::Pin::new(&mut self.body).poll_frame(cx);
            match &next {
                std::task::Poll::Ready(None) => self.terminal = true,
                std::task::Poll::Ready(Some(Err(_))) => {
                    self.terminal = true;
                    if let Some(o) = &mut self.report {
                        o.report.phase = "failed";
                    }
                }
                std::task::Poll::Ready(Some(Ok(_))) if self.body.is_end_stream() => {
                    self.terminal = true
                }
                _ => {}
            }
            if self.terminal {
                drop(self.report.take());
            }
            next
        }
        fn is_end_stream(&self) -> bool {
            self.body.is_end_stream()
        }
        fn size_hint(&self) -> http_body::SizeHint {
            self.body.size_hint()
        }
    }
    let report = observation.take();
    response.map(|body| {
        let terminal = http_body::Body::is_end_stream(&body);
        ReportBody {
            body,
            report,
            terminal,
        }
        .boxed_unsync()
        .into()
    })
}

#[cfg(test)]
mod semantic_tests {
    use super::*;
    #[test]
    fn already_shared_single_frame_json_needs_no_additional_allocation() {
        let payload = bytes::Bytes::from(vec![b'x'; 4096]);
        let _shared = payload.clone();
        let mut input = JsonInput {
            limit: payload.len(),
            ..Default::default()
        };
        let allocations = allocation_counter::measure(|| {
            assert!(input.push(&payload));
            let result = std::mem::take(&mut input).finish();
            assert_eq!(result.as_ptr(), payload.as_ptr());
            assert_eq!(result.len(), payload.len());
        });
        assert_eq!(allocations.count_total, 0);
    }
    #[test]
    fn fragmented_json_only_joins_at_finish_and_rejects_over_budget() {
        let mut input = JsonInput {
            limit: 8,
            ..Default::default()
        };
        let first = bytes::Bytes::from_static(b"abc");
        assert!(input.push(&first));
        assert_eq!(input.first.as_ref().unwrap().as_ptr(), first.as_ptr());
        assert!(input.push(&bytes::Bytes::from_static(b"defgh")));
        assert!(!input.push(&bytes::Bytes::from_static(b"i")));
        assert_eq!(input.len, 8);
        assert_eq!(input.finish().as_ref(), b"abcdefgh");
    }
    fn content(protocol: &str, value: &serde_json::Value) -> Option<Content> {
        super::content(protocol, Ref::Compat(value))
    }
    #[test]
    fn borrowed_semantics_match_compat_without_changing_wire_bytes() {
        let cases = [
            (
                "openai",
                r#"{"choices":[{"delta":{"content":"hello\n\u4e16\u754c"}}]}"#,
                Some(Content::Text),
                false,
            ),
            (
                "openai",
                r#"{"choices":[{"delta":{"content":"text","tool_calls":[{"function":{"name":"f"}}]}}]}"#,
                Some(Content::Text),
                true,
            ),
            (
                "openai",
                r#"{"choices":[{"delta":{"content":"a"}},{"delta":{"content":"b"}}]}"#,
                Some(Content::Text),
                true,
            ),
            (
                "openai",
                r#"{"choices":[{"delta":{"reasoning_content":"private"}}]}"#,
                None,
                true,
            ),
            (
                "openai",
                r#"{"choices":[{"delta":{"audio":{"data":"x"}}}]}"#,
                None,
                true,
            ),
            (
                "openai-responses",
                r#"{"type":"response.output_text.delta","delta":"hello"}"#,
                Some(Content::Text),
                false,
            ),
            (
                "openai-responses",
                r#"{"type":"response.function_call_arguments.delta","delta":"{}"}"#,
                Some(Content::Tool),
                true,
            ),
            (
                "openai-responses",
                r#"{"type":"response.reasoning_summary_text.delta","delta":"private"}"#,
                None,
                true,
            ),
            (
                "anthropic",
                r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}"#,
                Some(Content::Text),
                false,
            ),
            (
                "anthropic",
                r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"private"}}"#,
                None,
                true,
            ),
            (
                "gemini",
                r#"{"candidates":[{"content":{"parts":[{"text":"hello"}]}}]}"#,
                Some(Content::Text),
                false,
            ),
            (
                "gemini",
                r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"private"},{"text":"hello"}]}}]}"#,
                Some(Content::Text),
                true,
            ),
            (
                "gemini",
                r#"{"candidates":[{"content":{"parts":[{"inlineData":{}}]}}]}"#,
                None,
                true,
            ),
            (
                "openai",
                r#"{"usage":{"completion_tokens_details":{"reasoning_tokens":0}}}"#,
                None,
                false,
            ),
            (
                "openai",
                r#"{"usage":{"completion_tokens_details":{"reasoning_tokens":5}}}"#,
                None,
                true,
            ),
            ("openai", r#"{"error":{"message":"failure"}}"#, None, false),
        ];
        for (protocol, input, content, mixed) in cases {
            let original = input.as_bytes().to_vec();
            let compat: serde_json::Value = serde_json::from_slice(&original).unwrap();
            let expected = legacy_semantic(protocol, Ref::Compat(&compat));
            let actual = crate::json::with_slice(&original, |v| Ok(semantic(protocol, v))).unwrap();
            assert_eq!(actual, expected, "{protocol}: {input}");
            assert_eq!(actual.content, content, "{input}");
            assert_eq!(actual.mixed, mixed, "{input}");
            assert_eq!(original, input.as_bytes());
        }
        assert!(crate::json::with_slice(b"{invalid", |v| Ok(semantic("openai", v))).is_err());
    }
    #[test]
    fn openai_single_pass_matches_legacy_for_extensions_and_duplicates() {
        let deltas = [
            r#"{}"#,
            r#"null"#,
            r#"{"content":"hi"}"#,
            r#"{"content":"","refusal":"no"}"#,
            r#"{"content":"hi","content":""}"#,
            r#"{"audio":null,"reasoning_content":null}"#,
            r#"{"tool_calls":[{"function":{"name":"f"}}]}"#,
            r#"{"tool_calls":[{"function":{"arguments":"{}"}}],"tool_calls":[]}"#,
        ];
        let roots = [
            "",
            r#","error":null"#,
            r#","type":"error""#,
            r#","content_block":{"type":"thinking"}"#,
            r#","usage":{"completion_tokens_details":{"reasoning_tokens":0}}"#,
            r#","usage":{"completion_tokens_details":{"reasoning_tokens":3}}"#,
            r#","usage":{"completion_tokens_details":{"reasoning_tokens":"unknown"}}"#,
            r#","candidates":[{"content":{"parts":[{"thought":true}]}}]"#,
            r#","delta":{"type":"thinking_delta"}"#,
        ];
        for delta in deltas {
            for root in roots {
                for choices in [
                    format!(r#"[{{"delta":{delta}}}]"#),
                    format!(r#"[{{"delta":{delta}}},{{"delta":{{"content":"second"}}}}]"#),
                ] {
                    let input = format!(r#"{{"choices":{choices}{root}}}"#);
                    crate::json::with_slice(input.as_bytes(), |v| {
                        assert_eq!(
                            semantic("openai", v),
                            legacy_semantic("openai", v),
                            "{input}"
                        );
                        Ok(())
                    })
                    .unwrap();
                }
            }
        }
    }
    #[test]
    fn raw_text_delta_matches_general_observer_under_byte_mutations() {
        for input in [
            br#"{"choices":[{"delta":{"content":"hello"}}],"model":"m","id":"r","created":123}"#.as_slice(),
            br#"{"choices":[{"delta":{"refusal":"no\n\u4e16\u754c"},"index":0,"finish_reason":null}]}"#.as_slice(),
            br#"{"choices":[{"delta":{"content":"","role":"assistant"}}]}"#.as_slice(),
        ] {
            let mut cache = crate::json::raw::TextDeltaCache::default();
            assert!(cache.observe(input).is_some());
            let mut check = |raw: &[u8]| {
                let actual = cache.observe(raw);
                if let Some(text) = actual {
                    assert_eq!(Some(text), crate::json::raw::text_delta(raw), "{}", String::from_utf8_lossy(raw));
                    let expected = crate::json::with_slice(raw, |v| Ok(legacy_semantic("openai", v))).unwrap();
                    assert_eq!(expected, Semantic { content: text.then_some(Content::Text), scope_known: None, mixed: false }, "{}", String::from_utf8_lossy(raw));
                }
            };
            check(input);
            for pos in 0..input.len() {
                let mut deleted = input.to_vec(); deleted.remove(pos); check(&deleted);
                for byte in [b'"', b'\\', b'{', b'}', b'[', b']', b',', b':', 0, 0xff, b'0', b'n', b' '] {
                    let mut changed = input.to_vec(); changed[pos] = byte; check(&changed);
                    let mut inserted = input.to_vec(); inserted.insert(pos, byte); check(&inserted);
                }
            }
        }
    }
    #[test]
    fn warmed_borrowed_semantics_do_not_allocate_per_event() {
        let input = br#"{"choices":[{"delta":{"content":"hello\n\u4e16\u754c"}}]}"#;
        let run = || {
            std::hint::black_box(
                crate::json::with_slice(input, |v| Ok(semantic("openai", v))).unwrap(),
            );
        };
        for _ in 0..100 {
            run();
        }
        let allocations = allocation_counter::measure(|| {
            for _ in 0..1000 {
                run();
            }
        });
        assert_eq!(allocations.count_total, 0);
    }
    #[test]
    fn ttft_ignores_metadata_reasoning_heartbeat_and_empty_tools() {
        for value in [
            serde_json::json!({"choices":[{"delta":{"role":"assistant"}}]}),
            serde_json::json!({"choices":[{"delta":{"reasoning_content":"thinking"}}]}),
            serde_json::json!({"choices":[{"delta":{"tool_calls":[{"id":"tool","function":{}}]}}]}),
            serde_json::json!({"usage":{"completion_tokens":10}}),
        ] {
            assert_eq!(content("openai", &value), None);
        }
        assert_eq!(
            content(
                "openai",
                &serde_json::json!({"choices":[{"delta":{"content":"text"}}]})
            ),
            Some(Content::Text)
        );
        assert_eq!(
            content(
                "openai",
                &serde_json::json!({"choices":[{"delta":{"tool_calls":[{"function":{"name":"lookup"}}]}}]})
            ),
            Some(Content::Tool)
        );
        assert_eq!(
            content(
                "anthropic",
                &serde_json::json!({"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"private"}})
            ),
            None
        );
        assert_eq!(
            content(
                "gemini",
                &serde_json::json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"private"}]}}]})
            ),
            None
        );
        assert_eq!(
            content(
                "openai-responses",
                &serde_json::json!({"type":"response.output_text.delta","delta":"hello"})
            ),
            Some(Content::Text)
        );
    }
}
