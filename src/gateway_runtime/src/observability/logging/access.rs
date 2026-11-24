use super::{AccessFormat, LogLevel, Logs, bounded, emit, escaped, write_json};
use crate::{Error, access::TransportPeer, gateway::engine::body::WireBody};
use bytes::{Buf, Bytes};
use http::{Request, Response};
use http_body::{Body, Frame, SizeHint};
use serde::{Serialize, Serializer};
use std::{
    io::{self, Write},
    net::IpAddr,
};
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Common method/path snapshots stay inline. Long paths still obey the same
/// UTF-8 and privacy bounds; no query/header/request owner is retained.
#[derive(Default)]
struct LogText(smallvec::SmallVec<[u8; 32]>);
impl From<&str> for LogText {
    fn from(s: &str) -> Self {
        Self(s.as_bytes().into())
    }
}
impl std::ops::Deref for LogText {
    type Target = str;
    fn deref(&self) -> &str {
        std::str::from_utf8(&self.0).expect("UTF-8 snapshot")
    }
}
impl Serialize for LogText {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self)
    }
}
#[derive(Default, Serialize)]
pub(super) struct AccessRecord {
    log_type: &'static str,
    time_unix_ms: u64,
    request_id: u64,
    remote_addr: Option<IpAddr>,
    method: LogText,
    uri: LogText,
    #[serde(serialize_with = "serialize_version")]
    protocol: http::Version,
    status: u16,
    phase: &'static str,
    request_time: f64,
    request_bytes: u64,
    body_bytes_sent: u64,
    #[cfg(feature = "otel")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "super::serialize_hex")]
    trace_id: Option<[u8; 16]>,
    #[cfg(feature = "otel")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "super::serialize_hex")]
    span_id: Option<[u8; 8]>,
}
#[derive(Default)]
pub(crate) struct RequestLogState {
    origin: Option<(Instant, SystemTime)>,
    count_bytes: bool,
    bytes: AtomicU64,
    failed: AtomicBool,
    #[cfg(feature = "otel")]
    trace: std::sync::OnceLock<crate::telemetry::TraceContext>,
}
impl RequestLogState {
    pub(crate) fn origin(&self) -> Option<(Instant, SystemTime)> {
        self.origin
    }

    #[cfg(feature = "otel")]
    pub(crate) fn set_trace(&self, trace: Option<crate::telemetry::TraceContext>) {
        // A request publishes one immutable SERVER identity before dispatch.
        if let Some(trace) = trace {
            let _ = self.trace.set(trace);
        }
    }
    pub(crate) fn fail(&self) {
        self.failed.store(true, Relaxed);
    }
}
// One bounded instance-local cache, not admission: exhaustion allocates a
// fallback rather than dropping a log or blocking a producer. A cached shared
// state is reset ONLY when Arc::get_mut proves no older request can see it.
const CACHED_SLOTS: usize = 1024;
#[derive(Default)]
pub(super) struct AccessSlot {
    record: AccessRecord,
    state: Arc<RequestLogState>,
}
pub(super) fn slot_pool() -> crossbeam_queue::ArrayQueue<Box<AccessSlot>> {
    let slots = crossbeam_queue::ArrayQueue::new(CACHED_SLOTS);
    for _ in 0..CACHED_SLOTS {
        assert!(slots.push(new_slot()).is_ok());
    }
    slots
}
#[cold]
fn new_slot() -> Box<AccessSlot> {
    Box::new(AccessSlot::default())
}

/// Exactly one terminal record, including cancellation before response headers.
/// Bytes count frames handed to the transport, not acknowledged socket bytes.
pub struct RequestLog {
    logs: Arc<Logs>,
    slot: Option<Box<AccessSlot>>,
}
impl Logs {
    pub fn begin_request<B>(self: &Arc<Self>, request: &Request<B>, id: u64) -> Option<RequestLog> {
        if !self.enabled() {
            return None;
        }
        let access = self.config.access.enabled;
        let origin = access.then(|| (Instant::now(), SystemTime::now()));
        let mut slot = self
            .slots
            .as_ref()
            .and_then(|slots| slots.pop())
            .unwrap_or_else(new_slot);
        let state = RequestLogState {
            origin,
            count_bytes: access,
            ..Default::default()
        };
        if let Some(old) = Arc::get_mut(&mut slot.state) {
            *old = state;
        } else {
            // A retained request body/Output still owns the previous state.
            slot.state = Arc::new(state);
        }
        slot.record = AccessRecord {
            log_type: "access",
            time_unix_ms: origin.map_or(0, |(_, wall)| {
                wall.duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64
            }),
            request_id: id,
            remote_addr: access
                .then(|| {
                    request
                        .extensions()
                        .get::<TransportPeer>()
                        .map(|peer| peer.0.ip())
                })
                .flatten(),
            method: if access {
                bounded(request.method().as_str(), 32).into()
            } else {
                LogText::default()
            },
            uri: if access {
                bounded(request.uri().path(), 1024).into()
            } else {
                LogText::default()
            },
            protocol: request.version(),
            status: 499,
            phase: "cancelled",
            request_time: 0.0,
            request_bytes: 0,
            body_bytes_sent: 0,
            #[cfg(feature = "otel")]
            trace_id: None,
            #[cfg(feature = "otel")]
            span_id: None,
        };
        Some(RequestLog {
            logs: self.clone(),
            slot: Some(slot),
        })
    }
}
// HeaderValue must own its bytes; only its final allocation is needed. Do not
// allocate a temporary decimal String and copy it again through FromStr.
pub(crate) fn request_id_header(mut id: u64) -> http::HeaderValue {
    let mut digits = [0u8; 20];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (id % 10) as u8;
        id /= 10;
        if id == 0 {
            break;
        }
    }
    http::HeaderValue::from_bytes(&digits[start..]).expect("numeric request id")
}
impl RequestLog {
    fn slot(&self) -> &AccessSlot {
        self.slot.as_deref().expect("live request log")
    }
    fn slot_mut(&mut self) -> &mut AccessSlot {
        self.slot.as_deref_mut().expect("live request log")
    }
    pub(crate) fn state(&self) -> Arc<RequestLogState> {
        self.slot().state.clone()
    }
    pub(crate) fn request_body<B>(&self, body: B) -> RequestBody<B> {
        RequestBody {
            inner: body,
            state: self.state(),
        }
    }
    pub fn response(mut self, mut response: Response<WireBody>) -> Response<WireBody> {
        self.slot_mut().record.status = response.status().as_u16();
        self.slot_mut().record.phase = if response.body().is_end_stream() {
            "completed"
        } else {
            "cancelled"
        };
        if !response.headers().contains_key("x-request-id") {
            response.headers_mut().insert(
                "x-request-id",
                request_id_header(self.slot().record.request_id),
            );
        }
        response.map(|inner| inner.with_access(self))
    }
    pub(crate) fn observe_frame(
        &mut self,
        frame: &Poll<Option<Result<Frame<crate::gateway::engine::body::Output>, Error>>>,
        end_stream: bool,
    ) {
        let access = self.logs.config.access.enabled;
        let record = &mut self.slot_mut().record;
        match frame {
            Poll::Ready(Some(Ok(frame))) => {
                if access && let Some(data) = frame.data_ref() {
                    record.body_bytes_sent = record
                        .body_bytes_sent
                        .saturating_add(data.remaining() as u64);
                }
                if end_stream {
                    record.phase = "completed";
                }
            }
            Poll::Ready(None) if record.phase != "failed" => record.phase = "completed",
            Poll::Ready(Some(Err(_))) => record.phase = "failed",
            _ => {}
        }
    }
    fn finish(&self, slot: &mut AccessSlot) {
        slot.record.request_time = slot
            .state
            .origin
            .map_or(0., |(start, _)| start.elapsed().as_secs_f64());
        slot.record.request_bytes = slot.state.bytes.load(Relaxed);
        if slot.state.failed.load(Relaxed) && !(400..500).contains(&slot.record.status) {
            slot.record.phase = "failed";
        }
        let terminal_error = if slot.record.phase == "failed" {
            Some((LogLevel::Error, "response body failed"))
        } else if slot.record.phase == "cancelled" {
            Some((
                LogLevel::Warn,
                "request cancelled before response completion",
            ))
        } else if slot.record.status >= 500 {
            Some((LogLevel::Error, "gateway or upstream request failed"))
        } else if slot.record.status >= 400 {
            Some((LogLevel::Warn, "request rejected"))
        } else {
            None
        };
        if !self.logs.config.access.enabled && terminal_error.is_none() {
            return;
        }
        let request_id = slot.record.request_id;
        let status = slot.record.status;
        #[cfg(feature = "otel")]
        let trace = slot.state.trace.get().copied();
        #[cfg(not(feature = "otel"))]
        let trace = None;
        if self.logs.config.access.enabled {
            #[cfg(feature = "otel")]
            if let Some(trace) = trace {
                slot.record.trace_id = Some(trace.trace_id);
                slot.record.span_id = Some(trace.span_id);
            }
            emit(
                &self.logs.access,
                super::record::Event::Access(
                    std::mem::take(&mut slot.record),
                    self.logs.config.access.format,
                ),
            );
        }
        let Some((level, message)) = terminal_error else {
            return;
        };

        self.logs.error_context(
            level,
            "restai::request",
            message,
            Some(request_id),
            Some(status),
            trace,
        );
    }
}
impl Drop for RequestLog {
    fn drop(&mut self) {
        if let Some(mut slot) = self.slot.take() {
            self.finish(&mut slot);
            // Finish moves the access record into its sink; clear error-only
            // snapshots too, before retaining this slot across requests.
            slot.record = AccessRecord::default();
            if let Some(slots) = &self.logs.slots {
                let _ = slots.push(slot);
            }
        }
    }
}
pin_project_lite::pin_project! {
    pub(crate) struct RequestBody<B> {
        #[pin]
        inner: B,
        state: Arc<RequestLogState>,
    }
}
impl<B: Body<Data = Bytes>> Body for RequestBody<B> {
    type Data = Bytes;
    type Error = B::Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        let this = self.project();
        let frame = this.inner.poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &frame
            && this.state.count_bytes
            && let Some(data) = frame.data_ref()
        {
            this.state.bytes.fetch_add(data.len() as u64, Relaxed);
        }
        frame
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
impl AccessRecord {
    pub(super) fn write<W: Write>(&self, format: AccessFormat, out: &mut W) -> io::Result<()> {
        match format {
            AccessFormat::Json => write_json(out, self),
            // Privacy-preserving combined: remote user, referer and user agent omitted.
            AccessFormat::Combined => writeln!(
                out,
                "{} - - [{}] \"{} {} {:?}\" {} {} \"-\" \"-\" request_id={} request_time={:.6} phase={}",
                self.remote_addr
                    .map_or_else(|| "-".into(), |ip| ip.to_string()),
                combined_time(self.time_unix_ms),
                escaped(&self.method),
                escaped(&self.uri),
                self.protocol,
                self.status,
                self.body_bytes_sent,
                self.request_id,
                self.request_time,
                self.phase
            ),
        }
    }
}
fn serialize_version<S: Serializer>(
    version: &http::Version,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("{version:?}"))
}

fn combined_time(ms: u64) -> String {
    let date =
        httpdate::fmt_http_date(std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms));
    format!(
        "{}/{}/{}:{} +0000",
        &date[5..7],
        &date[8..11],
        &date[12..16],
        &date[17..25]
    )
}

#[cfg(test)]
mod performance_tests {
    use super::*;
    use http_body_util::BodyExt;
    #[test]
    fn request_id_header_is_exact_and_has_no_temporary_string_allocation() {
        for id in [0, 1, 9, 10, 999, u64::MAX] {
            assert_eq!(request_id_header(id).as_bytes(), id.to_string().as_bytes());
        }
        let allocations = allocation_counter::measure(|| {
            for id in 0..1000 {
                std::hint::black_box(request_id_header(id));
            }
        });
        assert_eq!(allocations.count_total, 1000);
    }
    #[cfg(feature = "otel")]
    #[test]
    fn trace_snapshot_is_write_once_without_per_request_mutex_allocation() {
        let trace = crate::telemetry::TraceContext {
            trace_id: [1; 16],
            span_id: [2; 8],
            parent_span_id: None,
            sampled: true,
        };
        let allocations = allocation_counter::measure(|| {
            for _ in 0..1000 {
                let state = RequestLogState::default();
                state.set_trace(None);
                assert!(state.trace.get().is_none());
                state.set_trace(Some(trace));
                state.set_trace(None);
                assert_eq!(state.trace.get().copied(), Some(trace));
            }
        });
        assert_eq!(allocations.count_total, 0);
    }
    #[test]
    fn deferred_snapshot_keeps_json_schema_combined_bytes_and_event_time() {
        let record = AccessRecord {
            log_type: "access",
            time_unix_ms: 0,
            request_id: 42,
            remote_addr: Some("2001:db8::1".parse().unwrap()),
            method: "GET".into(),
            uri: "/chat".into(),
            protocol: http::Version::HTTP_2,
            status: 200,
            phase: "completed",
            request_time: 1.25,
            request_bytes: 7,
            body_bytes_sent: 5,
            #[cfg(feature = "otel")]
            trace_id: Some([0xab; 16]),
            #[cfg(feature = "otel")]
            span_id: Some([0xcd; 8]),
        };
        let mut bytes = Vec::new();
        record.write(AccessFormat::Json, &mut bytes).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        let actual: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let expected = serde_json::json!({
            "log_type":"access","time_unix_ms":0,"request_id":42,
            "remote_addr":"2001:db8::1","method":"GET","uri":"/chat","protocol":"HTTP/2.0",
            "status":200,"phase":"completed","request_time":1.25,"request_bytes":7,"body_bytes_sent":5
        });
        #[cfg(feature = "otel")]
        let expected = {
            let mut e = expected;
            e["trace_id"] = "ab".repeat(16).into();
            e["span_id"] = "cd".repeat(8).into();
            e
        };
        assert_eq!(actual, expected);
        bytes.clear();
        record.write(AccessFormat::Combined, &mut bytes).unwrap();
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            "2001:db8::1 - - [01/Jan/1970:00:00:00 +0000] \"GET /chat HTTP/2.0\" 200 5 \"-\" \"-\" request_id=42 request_time=1.250000 phase=completed\n"
        );
    }
    #[test]
    fn error_only_success_skips_access_fields_and_formatting() {
        let mut config = super::super::LoggingConfig::default();
        config.error.enabled = true;
        let logs = Arc::new(Logs {
            config,
            access: vec![],
            error: vec![],
            slots: Some(slot_pool()),
        });
        let request = Request::post("/path?secret=hidden").body(()).unwrap();
        let run = || {
            let mut log = logs.begin_request(&request, 1).unwrap();
            assert!(log.slot_mut().record.method.is_empty());
            assert!(log.slot_mut().record.uri.is_empty());
            assert!(!log.slot().state.count_bytes);
            assert!(log.slot().state.origin().is_none());
            log.slot_mut().record.phase = "completed";
            log.slot_mut().record.status = 200;
        };
        run();
        let allocations = allocation_counter::measure(|| {
            for _ in 0..1000 {
                run();
            }
        });
        // The exclusively returned slot reuses both record and shared state.
        assert_eq!(allocations.count_total, 0);
    }

    fn cached_logs(capacity: usize) -> Arc<Logs> {
        let mut config = super::super::LoggingConfig::default();
        config.access.enabled = true;
        let slots = crossbeam_queue::ArrayQueue::new(capacity);
        for _ in 0..capacity {
            assert!(slots.push(new_slot()).is_ok());
        }
        Arc::new(Logs {
            config,
            access: vec![],
            error: vec![],
            slots: Some(slots),
        })
    }
    #[test]
    fn pooled_access_lifecycle_is_small_and_reuses_exclusive_storage() {
        assert_eq!(
            std::mem::size_of::<RequestLog>(),
            2 * std::mem::size_of::<usize>()
        );
        assert_eq!(
            std::mem::size_of::<WireBody>(),
            4 * std::mem::size_of::<usize>()
        );
        let logs = cached_logs(1);
        let request = Request::post("/chat?secret=not-retained").body(()).unwrap();
        let allocations = allocation_counter::measure(|| {
            for id in 0..1000 {
                let mut log = logs.begin_request(&request, id).unwrap();
                assert_eq!(&*log.slot().record.uri, "/chat");
                log.slot_mut().record.phase = "completed";
                log.slot_mut().record.status = 200;
            }
        });
        // Only the recorder: no HTTP body, header creation or real sink here.
        assert_eq!(allocations.count_total, 0);
        assert_eq!(logs.slots.as_ref().unwrap().len(), 1);
    }
    #[test]
    fn retained_state_is_never_reset_when_its_slot_is_reused() {
        let logs = cached_logs(1);
        let first = Request::get("/old").body(()).unwrap();
        let old = logs.begin_request(&first, 1).unwrap();
        let retained = old.state();
        retained.bytes.store(123, Relaxed);
        retained.fail();
        #[cfg(feature = "otel")]
        retained.set_trace(Some(crate::telemetry::TraceContext {
            trace_id: [1; 16],
            span_id: [2; 8],
            parent_span_id: None,
            sampled: true,
        }));
        drop(old);
        let second = Request::post("/new").body(()).unwrap();
        let new = logs.begin_request(&second, 2).unwrap();
        let state = new.state();
        assert!(!Arc::ptr_eq(&retained, &state));
        assert_eq!(retained.bytes.load(Relaxed), 123);
        assert!(retained.failed.load(Relaxed));
        assert_eq!(state.bytes.load(Relaxed), 0);
        assert!(!state.failed.load(Relaxed));
        #[cfg(feature = "otel")]
        {
            assert_eq!(retained.trace.get().unwrap().trace_id, [1; 16]);
            assert!(state.trace.get().is_none());
        }
        assert_eq!(&*new.slot().record.uri, "/new");
        assert_eq!(new.slot().record.request_id, 2);
        assert_eq!(new.slot().record.request_bytes, 0);
        assert_eq!(new.slot().record.body_bytes_sent, 0);
        assert_eq!(new.slot().record.status, 499);
        assert_eq!(new.slot().record.phase, "cancelled");
    }
    #[test]
    fn slot_cache_exhaustion_allocates_fallback_without_losing_requests() {
        let logs = cached_logs(1);
        let request = Request::get("/chat").body(()).unwrap();
        let pending: Vec<_> = (0..32)
            .map(|id| logs.begin_request(&request, id).unwrap())
            .collect();
        assert!(logs.slots.as_ref().unwrap().is_empty());
        for (id, log) in pending.iter().enumerate() {
            assert_eq!(log.slot().record.request_id, id as u64);
        }
        drop(pending);
        assert_eq!(logs.slots.as_ref().unwrap().len(), 1);
        let log = logs.begin_request(&request, 999).unwrap();
        assert_eq!(log.slot().record.request_id, 999);
        assert_eq!(log.slot().state.bytes.load(Relaxed), 0);
    }
    #[test]
    fn common_access_text_snapshots_are_inline_and_long_utf8_paths_remain_bounded() {
        let a = allocation_counter::measure(|| {
            for _ in 0..1000 {
                let method = LogText::from("POST");
                let path = LogText::from("/chat");
                assert!(!method.0.spilled() && !path.0.spilled());
                assert_eq!(&*method, "POST");
                assert_eq!(&*path, "/chat");
            }
        });
        assert_eq!(a.count_total, 0);
        let source = "🦀".repeat(500);
        let long = LogText::from(bounded(&source, 1024));
        assert!(long.len() <= 1024 && long.0.spilled());
        let wire = serde_json::to_string(&long).unwrap();
        assert_eq!(serde_json::from_str::<String>(&wire).unwrap(), &*long);
    }
    #[tokio::test]
    async fn inline_request_body_preserves_non_unpin_body_and_exact_size_hint() {
        struct NotUnpin {
            sent: std::cell::Cell<bool>,
            _pin: std::marker::PhantomPinned,
        }
        impl Body for NotUnpin {
            type Data = Bytes;
            type Error = std::convert::Infallible;
            fn poll_frame(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<std::result::Result<Frame<Bytes>, Self::Error>>> {
                Poll::Ready(if self.sent.replace(true) {
                    None
                } else {
                    Some(Ok(Frame::data(Bytes::from_static(b"abc"))))
                })
            }
            fn size_hint(&self) -> SizeHint {
                SizeHint::with_exact(if self.sent.get() { 0 } else { 3 })
            }
            fn is_end_stream(&self) -> bool {
                self.sent.get()
            }
        }
        let state = Arc::new(RequestLogState {
            count_bytes: true,
            ..Default::default()
        });
        let mut body = Box::pin(RequestBody {
            inner: NotUnpin {
                sent: std::cell::Cell::new(false),
                _pin: std::marker::PhantomPinned,
            },
            state: state.clone(),
        });
        assert_eq!(body.size_hint().exact(), Some(3));
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            b"abc"[..]
        );
        assert!(body.is_end_stream());
        assert!(body.frame().await.is_none());
        assert_eq!(state.bytes.load(Relaxed), 3);
    }
}
