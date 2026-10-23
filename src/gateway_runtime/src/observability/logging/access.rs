use super::{AccessFormat, LogLevel, Logs, bounded, emit, escaped, json_line, now_ms};
use crate::{Error, access::TransportPeer, gateway::engine::body::WireBody};
use bytes::{Buf, Bytes};
use http::{Request, Response};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use serde::Serialize;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::Instant,
};

#[derive(Serialize)]
struct AccessRecord {
    log_type: &'static str,
    time_unix_ms: u64,
    request_id: u64,
    remote_addr: Option<String>,
    method: String,
    uri: String,
    protocol: String,
    status: u16,
    phase: &'static str,
    request_time: f64,
    request_bytes: u64,
    body_bytes_sent: u64,
}
#[derive(Default)]
pub(crate) struct RequestLogState {
    bytes: AtomicU64,
    failed: AtomicBool,
}
impl RequestLogState {
    pub(crate) fn fail(&self) {
        self.failed.store(true, Relaxed);
    }
}
/// Exactly one terminal record, including cancellation before response headers.
/// Bytes count frames handed to the transport, not acknowledged socket bytes.
pub struct RequestLog {
    logs: Arc<Logs>,
    record: AccessRecord,
    started: Instant,
    state: Arc<RequestLogState>,
}
impl Logs {
    pub fn begin_request<B>(self: &Arc<Self>, request: &Request<B>, id: u64) -> Option<RequestLog> {
        self.enabled().then(|| RequestLog {
            logs: self.clone(),
            started: Instant::now(),
            state: Arc::new(RequestLogState::default()),
            record: AccessRecord {
                log_type: "access",
                time_unix_ms: now_ms(),
                request_id: id,
                remote_addr: request
                    .extensions()
                    .get::<TransportPeer>()
                    .map(|peer| peer.0.ip().to_string()),
                method: bounded(request.method().as_str(), 32).into(),
                uri: bounded(request.uri().path(), 1024).into(),
                protocol: format!("{:?}", request.version()),
                status: 499,
                phase: "cancelled",
                request_time: 0.0,
                request_bytes: 0,
                body_bytes_sent: 0,
            },
        })
    }
}
impl RequestLog {
    pub(crate) fn state(&self) -> Arc<RequestLogState> {
        self.state.clone()
    }
    pub(crate) fn request_body<B>(&self, body: B) -> RequestBody<B> {
        RequestBody {
            inner: Box::pin(body),
            state: self.state.clone(),
        }
    }
    pub fn response(mut self, mut response: Response<WireBody>) -> Response<WireBody> {
        self.record.status = response.status().as_u16();
        self.record.phase = if response.body().is_end_stream() {
            "completed"
        } else {
            "cancelled"
        };
        if !response.headers().contains_key("x-request-id") {
            response.headers_mut().insert(
                "x-request-id",
                self.record
                    .request_id
                    .to_string()
                    .parse()
                    .expect("numeric id"),
            );
        }
        response.map(|inner| AccessBody { inner, log: self }.boxed_unsync())
    }
}
impl Drop for RequestLog {
    fn drop(&mut self) {
        self.record.request_time = self.started.elapsed().as_secs_f64();
        self.record.request_bytes = self.state.bytes.load(Relaxed);
        if self.state.failed.load(Relaxed) && !(400..500).contains(&self.record.status) {
            self.record.phase = "failed";
        }
        if self.logs.config.access.enabled {
            let bytes = match self.logs.config.access.format {
                AccessFormat::Json => json_line(&self.record),
                // Privacy-preserving combined: remote user, referer and user agent omitted.
                AccessFormat::Combined => format!("{} - - [{}] \"{} {} {}\" {} {} \"-\" \"-\" request_id={} request_time={:.6} phase={}\n", self.record.remote_addr.as_deref().unwrap_or("-"), combined_time(self.record.time_unix_ms), escaped(&self.record.method), escaped(&self.record.uri), self.record.protocol, self.record.status, self.record.body_bytes_sent, self.record.request_id, self.record.request_time, self.record.phase).into_bytes(),
            };
            emit(&self.logs.access, bytes, LogLevel::Info);
        }
        let (level, message) = if self.record.phase == "failed" {
            (LogLevel::Error, "response body failed")
        } else if self.record.phase == "cancelled" {
            (
                LogLevel::Warn,
                "request cancelled before response completion",
            )
        } else if self.record.status >= 500 {
            (LogLevel::Error, "gateway or upstream request failed")
        } else if self.record.status >= 400 {
            (LogLevel::Warn, "request rejected")
        } else {
            return;
        };
        self.logs.error(
            level,
            "restai::request",
            message,
            Some(self.record.request_id),
            Some(self.record.status),
        );
    }
}
pub(crate) struct RequestBody<B> {
    inner: Pin<Box<B>>,
    state: Arc<RequestLogState>,
}
impl<B: Body<Data = Bytes>> Body for RequestBody<B> {
    type Data = Bytes;
    type Error = B::Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        let this = self.get_mut();
        let frame = this.inner.as_mut().poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &frame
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
struct AccessBody {
    // Drop the engine body first so its final failure state is visible to log.
    inner: WireBody,
    log: RequestLog,
}
impl Body for AccessBody {
    type Data = crate::gateway::engine::body::Output;
    type Error = Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Error>>> {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.inner).poll_frame(cx);
        match &frame {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.log.record.body_bytes_sent = this
                        .log
                        .record
                        .body_bytes_sent
                        .saturating_add(data.remaining() as u64);
                }
                if this.inner.is_end_stream() {
                    this.log.record.phase = "completed";
                }
            }
            Poll::Ready(None) if this.log.record.phase != "failed" => {
                this.log.record.phase = "completed";
            }
            Poll::Ready(Some(Err(_))) => this.log.record.phase = "failed",
            _ => {}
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
