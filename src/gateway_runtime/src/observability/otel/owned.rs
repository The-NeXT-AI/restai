//! Producer-owned single-call facts without per-request shared allocations.
//! SDK objects, attribute allocation and usage parsing run on the observation
//! lane. Eligible one-frame SSE stays owned; complex or fragmented streams
//! transfer the admission credit and original IDs/times to the shared observer.
use super::super::deferred::{Mailbox, Retained, Ticket};
use super::*;
use crate::protocol::ProtocolAdapter;

pub(super) struct Seed {
    runtime: Arc<Runtime>,
    route: Arc<str>,
    parent: SpanContext,
    identity: SpanContext,
    trace: Option<TraceContext>,
    method: &'static str,
    id: u64,
    protocol: &'static str,
    start: Instant,
    wall: SystemTime,
}
impl Seed {
    pub(super) fn new(
        runtime: Arc<Runtime>,
        route: Arc<str>,
        method: &http::Method,
        headers: &http::HeaderMap,
        id: u64,
        protocol: &str,
        origin: Option<(Instant, SystemTime)>,
    ) -> Self {
        let route = if route.len() > 256 {
            Arc::from("__overflow__")
        } else {
            route
        };
        let mut parent = SpanContext::empty_context();
        let mut parent_id = None;
        if runtime.config.traces.incoming_context == IncomingContext::Trusted {
            let mut values = headers.get_all("traceparent").iter();
            if let Some(value) = values
                .next()
                .filter(|_| values.next().is_none())
                .and_then(|v| v.to_str().ok())
                && let Some((trace, span, sampled)) =
                    super::super::super::trace::parse_parent(value)
            {
                parent_id = Some(span);
                parent = SpanContext::new(
                    TraceId::from_bytes(trace),
                    SpanId::from_bytes(span),
                    if sampled {
                        TraceFlags::SAMPLED
                    } else {
                        TraceFlags::default()
                    },
                    true,
                    TraceState::default(),
                );
            }
        }
        let method = match method.as_str() {
            "GET" => "GET",
            "POST" => "POST",
            "PUT" => "PUT",
            "DELETE" => "DELETE",
            "PATCH" => "PATCH",
            "HEAD" => "HEAD",
            "OPTIONS" => "OPTIONS",
            _ => "_OTHER",
        };
        let identity = if runtime.tracer.is_some() {
            super::super::identity::carrier(
                &parent,
                runtime.config.traces.sample_ratio.unwrap_or(0.1),
                SpanKind::Server,
            )
        } else {
            SpanContext::empty_context()
        };
        let trace = context_trace(&identity, parent_id);
        let start = origin.map_or_else(Instant::now, |o| o.0);
        let wall = if identity.is_sampled() {
            origin.map_or_else(SystemTime::now, |o| o.1)
        } else {
            SystemTime::UNIX_EPOCH
        };
        Self {
            runtime,
            route,
            parent,
            identity,
            trace,
            method,
            id,
            protocol: observation_protocol(protocol),
            start,
            wall,
        }
    }
    pub(super) fn into_shared(self, mailbox: Option<Arc<Mailbox>>) -> RequestObservation {
        let Self {
            runtime,
            route,
            parent,
            identity,
            trace,
            method,
            id,
            protocol,
            start,
            wall,
        } = self;
        let pending_span = runtime
            .tracer
            .as_ref()
            .filter(|_| identity.is_sampled())
            .map(|tracer| {
                let tracer = tracer.clone();
                let route = route.clone();
                Box::new(move || {
                    let mut builder = tracer.span_builder(format!("{method} {route}"));
                    builder.span_kind = Some(SpanKind::Server);
                    builder.start_time = Some(wall);
                    let actual = super::super::identity::build(
                        &tracer,
                        builder,
                        &parent_context(parent),
                        &identity,
                    );
                    if actual.span().is_recording() {
                        actual.span().set_attributes([
                            KeyValue::new("http.request.method", method),
                            KeyValue::new("http.route", route),
                            KeyValue::new("restai.request.id", id.to_string()),
                        ]);
                    }
                    actual
                }) as PendingSpan
            });
        RequestObservation {
            mailbox: mailbox.clone(),
            inner: Arc::new(RequestShared {
                trace,
                timing: RequestTiming {
                    mailbox: mailbox.as_ref().map_or_else(Weak::new, Arc::downgrade),
                    has_usage: AtomicBool::new(false),
                    json_usage: AtomicBool::new(false),
                    ended: OnceLock::new(),
                    downstream_done: AtomicBool::new(false),
                    transparent_delivery: AtomicBool::new(false),
                },
                current_call: Mutex::new(None),
                state: Mutex::new(RequestState {
                    pending_span,
                    runtime,
                    context: Context::new(),
                    route,
                    start,
                    wall,
                    stream: false,
                    first_downstream: None,
                    first_downstream_at: None,
                    current: None,
                    calls: 0,
                    multiple: false,
                    finished: false,
                    first_dispatch: false,
                    pre_dispatch: None,
                    upgraded: false,
                    protocol,
                    downstream_probe: None,
                    downstream_error: false,
                    deferred_usage: None,
                }),
            }),
        }
    }
}
struct OwnedCall {
    stream: bool,
    identity: SpanContext,
    method: http::Method,
    host: smallvec::SmallVec<[u8; 64]>,
    port: u16,
    protocol: &'static str,
    start: Instant,
    wall: SystemTime,
    status: u16,
    first_byte: Option<Instant>,
    ended: Option<(Instant, bool)>,
    failed: bool,
}
// Bounded, reusable storage belongs to the admitted slot, not the transport.
// Small JSON never pins an 8KiB network buffer or its Bytes owner until the
// background parser runs. Large responses retain the existing zero-copy path.
const INLINE_JSON_BYTES: usize = 1024;

struct OwnedUsage {
    adapter: Arc<dyn ProtocolAdapter>,
    json: JsonInput,
    inline_len: Option<usize>,
    retained: Option<Retained>,
}
const TERMINAL_SSE_MAX: u64 = 64 * 1024;
struct CapturedSse {
    adapter: Arc<dyn ProtocolAdapter>,
    bytes: bytes::Bytes,
    delivered: Instant,
    retained: Retained,
    max_event: usize,
}
#[derive(Default)]
struct StreamSummary {
    first: Option<(Duration, Content)>,
    first_out: Option<(Instant, Content)>,
    last: Option<Duration>,
    batches: usize,
    mixed: bool,
    scope_known: bool,
    decoder_seen: bool,
    observer_error: bool,
    downstream_error: bool,
}
enum OwnedSse {
    Captured(CapturedSse),
    Analyzed(StreamSummary),
}
pub(crate) struct OwnedSlot {
    data: Option<OwnedFacts>,
    inline_json: [u8; INLINE_JSON_BYTES],
}
impl OwnedSlot {
    pub(crate) fn empty() -> Self {
        Self {
            data: None,
            inline_json: [0; INLINE_JSON_BYTES],
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.data.is_none()
    }
}
pub(crate) struct OwnedFacts {
    seed: Seed,
    call: Option<OwnedCall>,
    usage: Option<OwnedUsage>,
    sse: Option<OwnedSse>,
    pre_dispatch: Option<f64>,
    ended: Option<Instant>,
    failure: Option<&'static str>,
}
pub(crate) struct OwnedRequest {
    pub(crate) ticket: Ticket,
    slot: Option<Box<OwnedSlot>>,
}
impl std::ops::Deref for OwnedRequest {
    type Target = OwnedFacts;
    fn deref(&self) -> &OwnedFacts {
        self.slot
            .as_ref()
            .expect("live owned slot")
            .data
            .as_ref()
            .expect("live facts")
    }
}
impl std::ops::DerefMut for OwnedRequest {
    fn deref_mut(&mut self) -> &mut OwnedFacts {
        self.slot
            .as_mut()
            .expect("live owned slot")
            .data
            .as_mut()
            .expect("live facts")
    }
}
impl Drop for OwnedRequest {
    fn drop(&mut self) {
        self.recycle();
    }
}
impl OwnedRequest {
    fn recycle(&mut self) {
        if let Some(mut slot) = self.slot.take() {
            slot.data = None;
            if self.ticket.admitted() {
                self.ticket.recycle_owned(slot);
            }
        }
    }
    fn take_facts(&mut self) -> OwnedFacts {
        self.slot
            .as_mut()
            .expect("owned slot")
            .data
            .take()
            .expect("live facts")
    }
    pub fn new(
        runtime: Arc<Runtime>,
        route: Arc<str>,
        method: &http::Method,
        headers: &http::HeaderMap,
        id: u64,
        protocol: &str,
        origin: (Instant, SystemTime),
    ) -> Self {
        let ticket = runtime.deferred.reserve_owned().unwrap_or_default();
        // Only saturation allocates a fallback shell so raw propagation and
        // the rejection report remain well-defined. Admitted requests allocate
        // neither this slot nor a mailbox/request/call shared object.
        let mut slot = if ticket.admitted() {
            ticket.checkout_owned()
        } else {
            Box::new(OwnedSlot::empty())
        };
        slot.data = Some(OwnedFacts {
            seed: Seed::new(runtime, route, method, headers, id, protocol, Some(origin)),
            call: None,
            usage: None,
            sse: None,
            pre_dispatch: None,
            ended: None,
            failure: None,
        });
        Self {
            ticket,
            slot: Some(slot),
        }
    }
    pub fn admitted(&self) -> bool {
        self.ticket.admitted()
    }
    pub fn trace(&self) -> Option<TraceContext> {
        self.seed.trace
    }
    pub fn begin(
        &mut self,
        method: &http::Method,
        url: &reqwest::Url,
        protocol: &str,
    ) -> Option<TraceContext> {
        assert!(
            self.call.is_none(),
            "single-call observer must promote before another call"
        );
        let start = Instant::now();
        self.pre_dispatch = Some(
            start
                .saturating_duration_since(self.seed.start)
                .as_secs_f64(),
        );
        let identity = if self.seed.runtime.tracer.is_some() {
            super::super::identity::carrier(
                &self.seed.identity,
                self.seed.runtime.config.traces.sample_ratio.unwrap_or(0.1),
                SpanKind::Client,
            )
        } else {
            SpanContext::empty_context()
        };
        let wall = if identity.is_sampled() {
            SystemTime::now()
        } else {
            SystemTime::UNIX_EPOCH
        };
        let trace = context_trace(&identity, None);
        self.call = Some(OwnedCall {
            stream: false,
            identity,
            method: method.clone(),
            host: if trace.is_some_and(|t| t.sampled) {
                url.host_str().unwrap_or_default().as_bytes().into()
            } else {
                Default::default()
            },
            port: url.port_or_known_default().unwrap_or(0),
            protocol: observation_protocol(protocol),
            start,
            wall,
            status: 0,
            first_byte: None,
            ended: None,
            failed: false,
        });
        trace
    }
    pub fn eligible_sse_length(&self, len: Option<u64>, max_event: usize) -> Option<usize> {
        self.call.as_ref().filter(|c| c.stream)?;
        len.filter(|n| *n != 0 && *n <= TERMINAL_SSE_MAX && max_event == DOWNSTREAM_EVENT_LIMIT)
            .map(|n| n as usize)
    }
    pub fn supports_terminal_sse(&self, max_event: usize) -> bool {
        self.admitted() && supported(self.seed.protocol) && max_event == DOWNSTREAM_EVENT_LIMIT
    }
    pub fn mark_stream(&mut self) {
        if let Some(call) = &mut self.call {
            call.stream = true;
        }
    }
    pub fn capture_sse(
        &mut self,
        adapter: Arc<dyn ProtocolAdapter>,
        data: &bytes::Bytes,
        expected: usize,
        at: Instant,
        max_event: usize,
    ) -> bool {
        if self.sse.is_some() {
            // Hyper's exact-length body cannot yield extra nonempty bytes.
            // Still fail optional analytics closed if a transport breaks it.
            self.sse = None;
            self.failure = Some("invalid_optional_sse");
            return true;
        }
        if data.len() != expected {
            return false;
        }
        let Some(retained) = self.ticket.try_retain_stream(data.len()) else {
            return false;
        };
        if let Some(call) = &mut self.call {
            call.first_byte = Some(at);
        }
        self.sse = Some(OwnedSse::Captured(CapturedSse {
            adapter,
            bytes: data.clone(),
            delivered: Instant::now(),
            retained,
            max_event,
        }));
        true
    }
    pub fn headers(&mut self, status: u16) {
        if let Some(c) = &mut self.call {
            c.status = status;
        }
    }
    pub fn bytes(&mut self, bytes: &bytes::Bytes) {
        if !bytes.is_empty()
            && let Some(c) = &mut self.call
            && c.first_byte.is_none()
        {
            c.first_byte = Some(Instant::now());
        }
    }
    pub fn call_end(&mut self, complete: bool, failed: bool) {
        if let Some(c) = &mut self.call {
            if c.ended.is_none() {
                c.ended = Some((Instant::now(), complete));
            }
            c.failed |= failed;
        }
    }
    #[cfg(test)]
    pub fn mark_end(&mut self) {
        self.mark_end_at(Instant::now());
    }
    pub(crate) fn mark_end_at(&mut self, at: Instant) {
        self.ended = Some(at);
    }
    fn invalidate(&mut self, reason: &'static str) {
        if self.failure.is_none() {
            if self.ticket.admitted() {
                self.ticket.overflow();
            }
            self.failure = Some(reason);
        }
    }
    pub fn defer_usage(
        &mut self,
        adapter: Arc<dyn ProtocolAdapter>,
        limit: usize,
        expected: usize,
    ) -> bool {
        if !self.ticket.admitted() {
            return false;
        }
        let inline_len = (expected <= INLINE_JSON_BYTES).then_some(0);
        // The 1KiB buffer is already paid for once per bounded slot. It retains
        // no transport allocation, so do not touch the cross-core byte counter
        // or clone a Shared Arc for every small JSON request. Heap-backed input
        // and promotion still reserve the full existing dynamic byte credit.
        let retained = if inline_len.is_some() {
            None
        } else if let Some(retained) = self.ticket.retain(expected) {
            Some(retained)
        } else {
            self.invalidate("observation_overflow");
            return true;
        };
        self.usage = Some(OwnedUsage {
            adapter,
            json: JsonInput {
                limit: expected.min(limit),
                ..Default::default()
            },
            inline_len,
            retained,
        });
        true
    }
    pub fn usage_chunk(&mut self, chunk: &bytes::Bytes) {
        if self.failure.is_some() {
            return;
        }
        let slot = self.slot.as_mut().expect("live owned slot");
        let facts = slot.data.as_mut().expect("live facts");
        let Some(u) = &mut facts.usage else { return };
        if let Some(len) = &mut u.inline_len {
            if chunk.len() > u.json.limit.saturating_sub(*len) {
                facts.failure = Some("invalid_optional_usage");
                return;
            }
            let end = *len + chunk.len();
            slot.inline_json[*len..end].copy_from_slice(chunk);
            *len = end;
            return;
        }
        if u.json.first.is_some() && u.json.rest.len() == u.json.rest.capacity() {
            let extra = u.json.rest.capacity().max(4);
            if !u
                .retained
                .as_mut()
                .expect("heap input credit")
                .grow(extra * std::mem::size_of::<bytes::Bytes>())
            {
                self.invalidate("observation_overflow");
                return;
            }
            u.json.rest.reserve_exact(extra);
        }
        if !u.json.push(chunk) {
            self.failure = Some("invalid_optional_usage");
        }
    }
    pub fn promote(mut self) -> RequestObservation {
        let mut facts = self.take_facts();
        // Promotion is a rare ownership split (streaming, unknown length,
        // errors, tools). Detach inline data before returning the slot; the
        // general observer must never borrow reusable producer storage.
        if let Some(u) = &mut facts.usage
            && let Some(len) = u.inline_len.take()
            && facts.failure.is_none()
        {
            if let Some(retained) = self.ticket.retain(len) {
                u.json.first = Some(bytes::Bytes::copy_from_slice(
                    &self.slot.as_ref().expect("owned slot").inline_json[..len],
                ));
                u.json.len = len;
                u.retained = Some(retained);
            } else {
                self.ticket.overflow();
                facts.failure = Some("observation_overflow");
            }
        }
        self.recycle();
        let mailbox = self
            .ticket
            .admitted()
            .then(|| std::mem::take(&mut self.ticket).into_mailbox());
        Self::materialize(facts, mailbox)
    }
    fn prepare_sse(&mut self, report: &mut RequestReport) {
        if !matches!(self.sse, Some(OwnedSse::Captured(_))) {
            return;
        }
        let Some(OwnedSse::Captured(sse)) = self.sse.take() else {
            unreachable!()
        };
        let call = self.call.as_ref().expect("captured SSE has a call");
        let mut state = call.state(
            &self.seed,
            self.seed.route.clone(),
            Context::new(),
            self.ended.unwrap_or_else(Instant::now),
            false,
        );
        let at = call.first_byte.expect("captured SSE timestamp");
        state.record_bytes(at);
        let mut usage = DeferredUsage {
            text_delta_has_no_usage: sse.adapter.text_delta_has_no_usage(),
            adapter: sse.adapter,
            decoder: Some(crate::sse::Decoder::new(sse.max_event)),
            record: BillingRecord::default(),
            complete: false,
            error: None,
            json: JsonInput::default(),
            retained: None,
        };
        let (first, invalid) = consume_usage_sse(&mut usage, Some(&mut state), true, &sse.bytes);
        let summary = StreamSummary {
            first: state.first_content,
            first_out: first.map(|kind| (sse.delivered, kind)),
            last: state.last_content,
            batches: state.batches,
            mixed: state.mixed,
            scope_known: state.scope_known,
            decoder_seen: state.decoder_seen,
            observer_error: state.observer_error,
            downstream_error: invalid && first.is_none(),
        };
        usage.apply(report, state.completed);
        // Release decoder references before moving transport credit to return.
        sse.retained.return_stream(sse.bytes);
        self.sse = Some(OwnedSse::Analyzed(summary));
        self.ticket.stream_terminal();
    }
    pub fn prepare(&mut self, report: &mut RequestReport) {
        if let Some(failure) = self.failure {
            report.error = Some(failure);
            report.usage_complete = false;
        }
        if !self.ticket.admitted() {
            return;
        }
        let source_complete = self
            .call
            .as_ref()
            .is_some_and(|c| c.ended.is_some_and(|(_, done)| done));
        if self.sse.is_some() {
            self.prepare_sse(report);
        }
        if let Some(u) = self.usage.take() {
            let inline = u
                .inline_len
                .map(|len| &self.slot.as_ref().expect("owned slot").inline_json[..len]);
            let usage = DeferredUsage {
                text_delta_has_no_usage: false,
                adapter: u.adapter,
                decoder: None,
                record: BillingRecord::default(),
                complete: false,
                error: self.failure,
                json: u.json,
                retained: u.retained,
            };
            if !usage.apply_with_inline(report, source_complete, inline) {
                self.ticket.overflow();
                self.failure = Some("observation_overflow");
            }
        }
    }
    pub fn finish(mut self, report: &RequestReport) -> Option<Ticket> {
        if !self.ticket.admitted() {
            return None;
        }
        let OwnedFacts {
            seed,
            call,
            pre_dispatch,
            ended,
            failure,
            sse,
            ..
        } = self.take_facts();
        self.recycle();
        let ended = ended.unwrap_or_else(Instant::now);
        let route = worker_route(&seed.route);
        let context = server_context(&seed);
        let stream = call.as_ref().is_some_and(|c| c.stream);
        let summary = if let Some(OwnedSse::Analyzed(summary)) = sse {
            summary
        } else {
            StreamSummary::default()
        };
        if let Some(c) = call {
            let context = client_context(&seed, &c);
            let mut state = c.state(
                &seed,
                route.clone(),
                context,
                ended,
                report.phase == "failed",
            );
            state.finished = true;
            state.first_content = summary.first;
            state.last_content = summary.last;
            state.batches = summary.batches;
            state.mixed = summary.mixed;
            state.scope_known = summary.scope_known;
            state.observer_error = failure.is_some() || summary.observer_error;
            state.decoder_seen = summary.decoder_seen;
            state.usage = if report.usage_complete {
                report.input_tokens.zip(report.output_tokens)
            } else {
                None
            };
            finish_call(&mut state, ended);
        }
        let mut state = RequestState {
            pending_span: None,
            runtime: seed.runtime,
            context,
            route,
            start: seed.start,
            wall: seed.wall,
            stream,
            first_downstream: None,
            first_downstream_at: None,
            current: None,
            calls: usize::from(pre_dispatch.is_some()),
            multiple: false,
            finished: true,
            first_dispatch: pre_dispatch.is_some(),
            pre_dispatch,
            upgraded: false,
            protocol: seed.protocol,
            downstream_probe: None,
            downstream_error: failure.is_some() || summary.downstream_error,
            deferred_usage: None,
        };
        if let Some((at, kind)) = summary.first_out {
            record_downstream(&mut state, kind, at);
        }
        finish_request(&mut state, report, ended, summary.decoder_seen);
        Some(std::mem::take(&mut self.ticket))
    }
    fn materialize(facts: OwnedFacts, mailbox: Option<Arc<Mailbox>>) -> RequestObservation {
        let OwnedFacts {
            seed,
            call,
            usage,
            sse: _,
            pre_dispatch,
            ended,
            failure,
        } = facts;
        let request = seed.into_shared(mailbox);
        if let Some(end) = ended {
            let _ = request.inner.timing.ended.set(end);
        }
        let mut s = request.inner.state.lock();
        s.pre_dispatch = pre_dispatch;
        s.first_dispatch = pre_dispatch.is_some();
        if let Some(call) = call {
            s.stream = call.stream;
            let pending_span = s
                .runtime
                .tracer
                .as_ref()
                .filter(|_| call.identity.is_sampled())
                .map(|tracer| {
                    let tracer = tracer.clone();
                    let parent = span_context(request.inner.trace);
                    let identity = call.identity.clone();
                    let method = call.method.clone();
                    let host = std::str::from_utf8(&call.host)
                        .expect("URL host")
                        .to_owned();
                    let port = call.port;
                    let wall = call.wall;
                    Box::new(move || {
                        let mut builder =
                            tracer.span_builder(format!("{} upstream", method.as_str()));
                        builder.span_kind = Some(SpanKind::Client);
                        builder.start_time = Some(wall);
                        let actual = super::super::identity::build(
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
            let control = CallControl::default();
            control.status.store(call.status, Ordering::Release);
            if let Some(at) = call.first_byte {
                let _ = control.first_byte.set(at);
            }
            if let Some(end) = call.ended {
                let _ = control.ended.set(end);
            }
            control.failed.store(call.failed, Ordering::Release);
            let attempt = Attempt {
                trace: context_trace(&call.identity, None),
                stream: call.stream,
                mailbox: request.mailbox.clone(),
                inner: Arc::new(CallShared {
                    control,
                    state: Mutex::new(CallState {
                        pending_span,
                        runtime: s.runtime.clone(),
                        context: Context::new(),
                        route: s.route.clone(),
                        protocol: call.protocol,
                        stream: call.stream,
                        start: call.start,
                        wall: call.wall,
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
                        observer_error: failure.is_some(),
                        usage: None,
                        probe: None,
                        decoder_seen: false,
                        batch_time: None,
                    }),
                }),
            };
            s.calls = 1;
            s.current = Some(attempt.clone());
            *request.inner.current_call.lock() = Some(attempt);
        }
        if let Some(u) = usage {
            request
                .inner
                .timing
                .has_usage
                .store(true, Ordering::Release);
            request
                .inner
                .timing
                .json_usage
                .store(true, Ordering::Release);
            s.deferred_usage = Some(DeferredUsage {
                text_delta_has_no_usage: false,
                adapter: u.adapter,
                decoder: None,
                record: BillingRecord::default(),
                complete: false,
                error: failure,
                json: u.json,
                retained: u.retained,
            });
        }
        s.downstream_error = failure.is_some();
        drop(s);
        request
    }
}

impl OwnedCall {
    fn state(
        &self,
        seed: &Seed,
        route: Arc<str>,
        context: Context,
        ended: Instant,
        report_failed: bool,
    ) -> CallState {
        let (end, completed) = self.ended.unwrap_or((ended, false));
        CallState {
            pending_span: None,
            runtime: seed.runtime.clone(),
            context,
            route,
            protocol: self.protocol,
            stream: self.stream,
            start: self.start,
            wall: self.wall,
            status: self.status,
            ended: Some(end.saturating_duration_since(self.start)),
            completed,
            finished: false,
            failed: !completed && (self.failed || report_failed),
            first_byte: self
                .first_byte
                .map(|at| at.saturating_duration_since(self.start)),
            first_content: None,
            last_content: None,
            batches: 0,
            mixed: false,
            scope_known: false,
            observer_error: false,
            usage: None,
            probe: None,
            decoder_seen: false,
            batch_time: None,
        }
    }
}

fn server_context(seed: &Seed) -> Context {
    let Some(tracer) = seed
        .runtime
        .tracer
        .as_ref()
        .filter(|_| seed.identity.is_sampled())
    else {
        return Context::new();
    };
    let mut builder = tracer.span_builder(format!("{} {}", seed.method, seed.route));
    builder.span_kind = Some(SpanKind::Server);
    builder.start_time = Some(seed.wall);
    let cx = super::super::identity::build(
        tracer,
        builder,
        &parent_context(seed.parent.clone()),
        &seed.identity,
    );
    if cx.span().is_recording() {
        cx.span().set_attributes([
            KeyValue::new("http.request.method", seed.method),
            KeyValue::new("http.route", seed.route.to_string()),
            KeyValue::new("restai.request.id", seed.id.to_string()),
        ]);
    }
    cx
}
fn client_context(seed: &Seed, call: &OwnedCall) -> Context {
    let Some(tracer) = seed
        .runtime
        .tracer
        .as_ref()
        .filter(|_| call.identity.is_sampled())
    else {
        return Context::new();
    };
    let mut builder = tracer.span_builder(format!("{} upstream", call.method.as_str()));
    builder.span_kind = Some(SpanKind::Client);
    builder.start_time = Some(call.wall);
    let cx = super::super::identity::build(
        tracer,
        builder,
        &parent_context(seed.identity.clone()),
        &call.identity,
    );
    if cx.span().is_recording() {
        cx.span().set_attributes([
            KeyValue::new("http.request.method", call.method.as_str().to_owned()),
            KeyValue::new(
                "server.address",
                std::str::from_utf8(&call.host)
                    .expect("URL host")
                    .to_owned(),
            ),
            KeyValue::new("server.port", i64::from(call.port)),
        ]);
    }
    cx
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn owned_handle_stays_small_in_the_disabled_request_lifecycle() {
        assert!(std::mem::size_of::<OwnedRequest>() <= 2 * std::mem::size_of::<usize>());
        assert!(std::mem::size_of::<super::super::super::super::metrics::Observation>() < 640);
    }
}
