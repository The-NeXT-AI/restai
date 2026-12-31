//! Scatter/gather HTTP data and ownership for fixed-length responses.
use super::{Body, Lifecycle};
use crate::{
    Result,
    buffer::{BufferChain, PooledBytes},
    sse::Event,
    state::Phase,
};
use bytes::{Buf, Bytes, BytesMut};
use futures_util::Stream;
use http_body::Frame;
use http_body_util::{BodyExt, Full, StreamBody};
use std::{convert::Infallible, io::IoSlice, pin::Pin};

// Keep the optional log handle small and inline. Wrapping a boxed WireBody in
// another boxed AccessBody used to allocate a ~248-byte object per response.
// Field order matters: engine body drops before the final access/error log.
pub struct WireBody {
    inner: Body<Output>,
    access: Option<crate::logging::RequestLog>,
}
impl From<Body<Output>> for WireBody {
    fn from(inner: Body<Output>) -> Self {
        Self {
            inner,
            access: None,
        }
    }
}
impl WireBody {
    pub(crate) fn with_access(mut self, log: crate::logging::RequestLog) -> Self {
        assert!(self.access.is_none(), "one access lifecycle per response");
        self.access = Some(log);
        self
    }
}
impl http_body::Body for WireBody {
    type Data = Output;
    type Error = crate::Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Output>>>> {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.inner).poll_frame(cx);
        if let Some(log) = &mut this.access {
            log.observe_frame(&frame, this.inner.is_end_stream());
        }
        frame
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}
type Frames = Pin<Box<dyn Stream<Item = Result<Frame<Output>>> + Send>>;

// Buffered/known-length outputs box one request lifetime. Unknown-length media
// shares one Arc across frames, without per-frame heap allocation. Text/SSE fast
// paths keep no frame guard. Keep payload slices separate for writev.
pub struct Output {
    chain: BufferChain,
    lifetime: Option<OutputLifetime>,
}
enum OutputLifetime {
    Catalog {
        _budget: Box<super::limits::BodyLease>,
    },
    Buffered(Box<BufferedLifetime>),
    UnknownLength {
        shared: std::sync::Arc<UnknownLengthLifetime>,
        consumed: bool,
    },
}
impl OutputLifetime {
    fn consumed(&mut self) {
        match self {
            Self::Catalog { .. } => {}
            Self::Buffered(inner) => {
                if inner.life.ctx.state.phase() == Phase::Streaming {
                    let _ = inner.life.ctx.state.advance(Phase::Completed);
                }
            }
            Self::UnknownLength { consumed, .. } => *consumed = true,
        }
    }
}
impl Drop for OutputLifetime {
    fn drop(&mut self) {
        if let Self::UnknownLength {
            shared,
            consumed: false,
        } = self
        {
            shared
                .discarded
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}
struct UnknownLengthLifetime {
    life: std::sync::Mutex<Lifecycle>,
    produced: std::sync::atomic::AtomicBool,
    discarded: std::sync::atomic::AtomicBool,
}
impl UnknownLengthLifetime {
    fn fail(&self) -> Result<()> {
        self.life
            .lock()
            .expect("unknown-length lifetime poisoned")
            .ctx
            .state
            .advance(Phase::Failed)
    }
    fn chunk(&self, n: usize) {
        if let Some(o) = &mut self
            .life
            .lock()
            .expect("unknown-length lifetime poisoned")
            .observation
        {
            o.chunk(n, false);
        }
    }
}
impl Drop for UnknownLengthLifetime {
    fn drop(&mut self) {
        let life = self
            .life
            .get_mut()
            .expect("unknown-length lifetime poisoned");
        life.upstream_complete = *self.produced.get_mut();
        if life.upstream_complete
            && !*self.discarded.get_mut()
            && life.ctx.state.phase() == Phase::Streaming
        {
            let _ = life.ctx.state.advance(Phase::Completed);
        }
    }
}
struct BufferedLifetime {
    life: Lifecycle,
    _owner: Option<PooledBytes>,
}
#[cfg(feature = "otel")]
impl Output {
    pub(crate) fn telemetry_snapshot(&self) -> BufferChain {
        let mut chain = BufferChain::default();
        for segment in self.chain.shared_segments() {
            chain.push(segment);
        }
        chain
    }
}
impl From<Bytes> for Output {
    fn from(bytes: Bytes) -> Self {
        BufferChain::from(bytes).into()
    }
}
impl From<BufferChain> for Output {
    fn from(chain: BufferChain) -> Self {
        Self {
            chain,
            lifetime: None,
        }
    }
}
impl Buf for Output {
    fn remaining(&self) -> usize {
        self.chain.remaining()
    }
    fn chunk(&self) -> &[u8] {
        self.chain.chunk()
    }
    fn advance(&mut self, count: usize) {
        self.chain.advance(count);
    }
    fn chunks_vectored<'a>(&'a self, dst: &mut [IoSlice<'a>]) -> usize {
        self.chain.chunks_vectored(dst)
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        if self.chain.is_empty()
            && let Some(lifetime) = &mut self.lifetime
        {
            // Content-Length lets Hyper omit the final body poll. The guard
            // travels with the data, so partial writes/cancellation retain the
            // permit and finalize as Cancelled, not spuriously Completed.
            lifetime.consumed();
        }
    }
}
// Coalesce only events already produced by the current parser/filter batch.
// This iterator never polls upstream, waits for more events, or creates a queue.
// A single oversized event keeps its scatter/gather representation; its existing
// protocol/event limits still apply, without an extra large payload copy.
const MAX_SSE_BATCH_BYTES: usize = 64 * 1024;

pub(super) struct EventBatches<'a> {
    events: std::vec::Drain<'a, Event>,
    failed: bool,
}

pub(super) fn event_batches(events: &mut Vec<Event>) -> EventBatches<'_> {
    EventBatches {
        events: events.drain(..),
        failed: false,
    }
}

impl EventBatches<'_> {
    fn encode_next(&mut self) -> Result<Output> {
        if self.events.len() == 1 {
            return self
                .events
                .next()
                .expect("nonempty batch")
                .encode()
                .map(Into::into);
        }
        let mut count = 0;
        let mut len = 0usize;
        for event in self.events.as_slice() {
            let event_len = event.encoded_len()?;
            if count != 0 && event_len > MAX_SSE_BATCH_BYTES.saturating_sub(len) {
                break;
            }
            len = len.saturating_add(event_len);
            count += 1;
            if len >= MAX_SSE_BATCH_BYTES {
                break;
            }
        }
        if count == 1 {
            return self
                .events
                .next()
                .expect("nonempty batch")
                .encode()
                .map(Into::into);
        }
        let mut bytes = BytesMut::with_capacity(len);
        for event in self.events.by_ref().take(count) {
            event.encode_into(&mut bytes)?;
        }
        Ok(bytes.freeze().into())
    }
}

impl Iterator for EventBatches<'_> {
    type Item = Result<Output>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.events.len() == 0 {
            return None;
        }
        let output = self.encode_next();
        self.failed = output.is_err();
        Some(output)
    }
}

pub(crate) fn frames(s: impl Stream<Item = Result<Frame<Output>>> + Send + 'static) -> WireBody {
    StreamBody::new(Box::pin(s) as Frames).boxed_unsync().into()
}
pub(crate) fn full(data: Bytes) -> WireBody {
    Full::new(Output::from(data))
        .map_err(|never: Infallible| match never {})
        .boxed_unsync()
        .into()
}
pub(super) fn catalog_body(bytes: Bytes, budget: super::limits::BodyLease) -> WireBody {
    let output = Output {
        chain: bytes.into(),
        lifetime: Some(OutputLifetime::Catalog {
            _budget: Box::new(budget),
        }),
    };
    Full::new(output)
        .map_err(|never: Infallible| match never {})
        .boxed_unsync()
        .into()
}
pub(super) fn json_body(output: Bytes, owner: Option<PooledBytes>, life: Lifecycle) -> WireBody {
    let output = Output {
        chain: output.into(),
        lifetime: Some(OutputLifetime::Buffered(Box::new(BufferedLifetime {
            life,
            _owner: owner,
        }))),
    };
    Full::new(output)
        .map_err(|never: Infallible| match never {})
        .boxed_unsync()
        .into()
}

// StreamBody cannot report EOS until the next poll. Hyper would have to send
// an extra empty HTTP/2 DATA frame, even though we know which chunk is last.
pin_project_lite::pin_project! {
    struct FixedBody<S> {
        #[pin]
        chunks: S,
        ended: bool,
    }
}

impl<S: Stream<Item = Result<(Output, bool)>>> http_body::Body for FixedBody<S> {
    type Data = Output;
    type Error = crate::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Output>>>> {
        let this = self.project();
        if *this.ended {
            return std::task::Poll::Ready(None);
        }
        this.chunks.poll_next(cx).map(|chunk| {
            chunk.map(|result| {
                result.map(|(data, last)| {
                    *this.ended = last;
                    Frame::data(data)
                })
            })
        })
    }

    fn is_end_stream(&self) -> bool {
        self.ended
    }
}

// Old edges can send END_STREAM separately. Consume it before releasing
// the last chunk: a Content-Length consumer need never poll us again.
// One deadline covers the entire tail, not each individual empty frame.
async fn finish_tunnel_body(
    upstream: &mut (impl Stream<Item = reqwest::Result<Bytes>> + Unpin),
    budget: std::time::Duration,
    life: &mut Lifecycle,
) -> Result<()> {
    use futures_util::StreamExt;
    let finish = async {
        while let Some(chunk) = upstream.next().await {
            if !chunk.map_err(crate::Error::http)?.is_empty() {
                return Err(crate::Error::Protocol(
                    "upstream Content-Length mismatch".into(),
                ));
            }
        }
        Ok(())
    };
    let result = tokio::time::timeout(budget, finish)
        .await
        .unwrap_or(Err(crate::Error::Timeout("federation response end")));
    if result.is_err() {
        life.ctx.state.advance(Phase::Failed)?;
    }
    result
}

/// Known-length, opaque same-protocol JSON can bypass full-body buffering.
/// The final data frame owns the lifecycle: Hyper may not poll a known-size
/// body again after consuming its last byte.
pub(super) async fn raw_json(
    response: super::transport::UpstreamResponse,
    mut life: Lifecycle,
    length: u64,
    read_timeout: Option<std::time::Duration>,
    tunnel_end_timeout: Option<std::time::Duration>,
) -> Result<WireBody> {
    use futures_util::StreamExt;
    if length == 0 {
        if let Some(budget) = tunnel_end_timeout {
            finish_tunnel_body(&mut response.bytes_stream(), budget, &mut life).await?;
        }
        life.upstream_complete = true;
        life.ctx.state.advance(Phase::Completed)?;
        return Ok(full(Bytes::new()));
    }
    let chunks = async_stream::try_stream! {
        let mut upstream = response.bytes_stream();
        let mut remaining = length;
        let mut read_remaining = read_timeout;
        loop {
            let next = if let Some(budget) = &mut read_remaining {
                let waiting = tokio::time::Instant::now();
                let next = tokio::time::timeout(*budget, upstream.next()).await;
                *budget = budget.saturating_sub(waiting.elapsed());
                next
            } else {
                Ok(upstream.next().await)
            };
            let chunk = match next {
                Ok(Some(Ok(bytes))) => bytes,
                error => {
                    life.ctx.state.advance(Phase::Failed)?;
                    let error = if error.is_err() { crate::Error::Timeout("upstream response body") }
                        else { crate::Error::Protocol("incomplete upstream response body".into()) };
                    Err::<(), _>(error)?;
                    unreachable!();
                }
            };
            if chunk.is_empty() { continue; }
            #[cfg(feature="otel")]
            if let Some(owned) = life.observation.as_mut().and_then(|o| o.owned.as_mut()) { owned.bytes(&chunk); }
            if chunk.len() as u64 > remaining {
                life.ctx.state.advance(Phase::Failed)?;
                Err::<(), _>(crate::Error::Protocol("upstream Content-Length mismatch".into()))?;
            }
            if let Some(o) = &mut life.observation {
                o.chunk(chunk.len(),false);
                #[cfg(feature="otel")]
                if let Some(owned)=&mut o.owned {owned.usage_chunk(&chunk);} else if let Some(otel)=&o.otel {otel.usage_chunk(&chunk);}
            }
            remaining -= chunk.len() as u64;
            let mut output = Output::from(chunk);
            if remaining != 0 {
                yield (output, false);
                continue;
            }
            if let Some(budget) = tunnel_end_timeout {
                finish_tunnel_body(&mut upstream, budget, &mut life).await?;
            }
            // Release the upstream stream slot at EOF, independently of
            // downstream delivery. Output retains the request admission guard.
            drop(upstream);
            life.upstream_complete = true;
            #[cfg(feature="otel")]
            if let Some(o) = &mut life.observation { o.end_upstream(true, false); }
            output.lifetime = Some(OutputLifetime::Buffered(Box::new(BufferedLifetime { life, _owner: None })));
            yield (output, true);
            break;
        }
    };
    Ok(FixedBody {
        chunks,
        ended: false,
    }
    .boxed_unsync()
    .into())
}

// A Bytes adapter cannot observe the consumer's byte cursor. Its completion
// means all application frames were handed off, not network delivery.
pub(crate) struct BridgeLifetime {
    inner: std::sync::Mutex<Option<OutputLifetime>>,
    produced: std::sync::atomic::AtomicBool,
}
impl BridgeLifetime {
    pub(crate) fn produced(&self) {
        self.produced
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
impl Drop for BridgeLifetime {
    fn drop(&mut self) {
        if let Some(mut inner) = self.inner.get_mut().expect("body lifetime poisoned").take() {
            if self.produced.load(std::sync::atomic::Ordering::Acquire) {
                inner.consumed();
            }
            drop(inner);
        }
    }
}
impl Output {
    pub(crate) fn into_bridge(mut self) -> (Vec<Bytes>, Option<std::sync::Arc<BridgeLifetime>>) {
        let segments = std::mem::take(&mut self.chain).into_iter().collect();
        let lifetime = self.lifetime.take().map(|inner| {
            std::sync::Arc::new(BridgeLifetime {
                inner: std::sync::Mutex::new(Some(inner)),
                produced: std::sync::atomic::AtomicBool::new(false),
            })
        });
        (segments, lifetime)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{Filter, RequestContext};
    use std::sync::{Arc, Mutex};
    use tokio::sync::Semaphore;

    struct Finish(Arc<Mutex<Option<Phase>>>);
    impl Filter for Finish {
        fn on_finish(&mut self, ctx: &RequestContext) {
            *self.0.lock().unwrap() = Some(ctx.state.phase());
        }
    }
    fn lifecycle() -> (Lifecycle, Arc<Semaphore>, Arc<Mutex<Option<Phase>>>) {
        let semaphore = Arc::new(Semaphore::new(1));
        let finished = Arc::new(Mutex::new(None));
        let mut ctx = RequestContext::new(1, "/test".into());
        for phase in [
            Phase::Reading,
            Phase::Routing,
            Phase::Connecting,
            Phase::Headers,
            Phase::Streaming,
        ] {
            ctx.state.advance(phase).unwrap();
        }
        let life = Lifecycle {
            log_state: None,
            byok: None,
            byok_active: false,
            upstream_complete: false,
            server_tool_run: false,
            manual_channel: None,
            routing_identity: None,
            credentials: None,
            credential_attempts: None,
            server_tool_resources: None,
            access: None,
            observation: None,
            schedule: None,
            deployment: None,
            ctx,
            filters: vec![Box::new(Finish(finished.clone()))],
            _permit: Some(semaphore.clone().try_acquire_owned().unwrap()),
            _scopes: smallvec::SmallVec::new(),
            observer: None,
            _body_budget: super::super::Resources::new(
                &crate::config::Config::default(),
                &crate::InstanceLimits::default(),
                Arc::new(crate::integrations::tasks::Tasks::default()),
            )
            .bodies
            .lease(),
        };
        (life, semaphore, finished)
    }
    fn upstream(
        chunks: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    ) -> super::super::transport::UpstreamResponse {
        let response = http::Response::builder()
            .version(http::Version::HTTP_2)
            .body(reqwest::Body::wrap_stream(chunks))
            .unwrap();
        super::super::transport::UpstreamResponse::new(response.into(), None)
    }

    #[tokio::test]
    async fn raw_body_signals_end_on_last_data_and_keeps_the_write_guard() {
        use http_body::Body as _;
        for (parts, partial) in [(vec!["abc"], false), (vec!["a", "", "bc"], true)] {
            let (life, semaphore, finished) = lifecycle();
            let response = upstream(futures_util::stream::iter(
                parts
                    .into_iter()
                    .map(|s| Ok(Bytes::from_static(s.as_bytes()))),
            ));
            let mut body = raw_json(response, life, 3, None, None).await.unwrap();
            assert!(!body.is_end_stream());
            if partial {
                let mut first = body
                    .frame()
                    .await
                    .unwrap()
                    .unwrap()
                    .into_data()
                    .ok()
                    .unwrap();
                assert_eq!(first.copy_to_bytes(1), "a");
                assert!(!body.is_end_stream());
            }
            let mut last = body
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .ok()
                .unwrap();
            assert!(body.is_end_stream());
            drop(body);
            assert_eq!(semaphore.available_permits(), 0);
            last.advance(if partial { 1 } else { 3 });
            drop(last);
            assert_eq!(semaphore.available_permits(), 1);
            assert_eq!(
                *finished.lock().unwrap(),
                Some(if partial {
                    Phase::Cancelled
                } else {
                    Phase::Completed
                })
            );
        }
    }

    #[tokio::test]
    async fn tunnel_waits_for_legacy_end_even_when_content_length_is_zero() {
        use http_body::Body as _;
        for length in [0, 1] {
            let (life, semaphore, finished) = lifecycle();
            let (send, recv) = tokio::sync::oneshot::channel::<()>();
            let response = upstream(async_stream::stream! {
                if length != 0 { yield Ok(Bytes::from_static(b"x")); }
                recv.await.unwrap();
                yield Ok(Bytes::new());
            });
            let read = async {
                let mut body = raw_json(
                    response,
                    life,
                    length,
                    None,
                    Some(std::time::Duration::from_secs(5)),
                )
                .await
                .unwrap();
                if length == 1 {
                    let mut last = body
                        .frame()
                        .await
                        .unwrap()
                        .unwrap()
                        .into_data()
                        .ok()
                        .unwrap();
                    assert_eq!(last.copy_to_bytes(1), "x");
                }
                assert!(body.is_end_stream());
                assert!(body.frame().await.is_none());
            };
            tokio::pin!(read);
            assert!(futures_util::poll!(&mut read).is_pending());
            assert_eq!(semaphore.available_permits(), 0);
            send.send(()).unwrap();
            read.await;
            assert_eq!(*finished.lock().unwrap(), Some(Phase::Completed));
            assert_eq!(semaphore.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn tunnel_rejects_extra_data_truncation_and_failed_tail() {
        for chunks in [
            vec![Ok(Bytes::from_static(b"xy"))],
            vec![Ok(Bytes::from_static(b"x")), Ok(Bytes::from_static(b"y"))],
            vec![
                Ok(Bytes::from_static(b"x")),
                Err(std::io::Error::other("reset")),
            ],
            vec![],
        ] {
            let (life, semaphore, finished) = lifecycle();
            let response = upstream(futures_util::stream::iter(chunks));
            let mut body = raw_json(
                response,
                life,
                1,
                None,
                Some(std::time::Duration::from_secs(1)),
            )
            .await
            .unwrap();
            assert!(body.frame().await.unwrap().is_err());
            drop(body);
            assert_eq!(semaphore.available_permits(), 1);
            assert_eq!(*finished.lock().unwrap(), Some(Phase::Failed));
        }
    }

    #[tokio::test]
    async fn tunnel_end_deadline_and_cancellation_release_admission() {
        use futures_util::StreamExt;
        for cancel in [false, true] {
            let (life, semaphore, finished) = lifecycle();
            let response = upstream(
                futures_util::stream::iter([Ok(Bytes::from_static(b"x"))])
                    .chain(futures_util::stream::pending()),
            );
            let budget = std::time::Duration::from_millis(if cancel { 5000 } else { 5 });
            let mut body = raw_json(response, life, 1, None, Some(budget))
                .await
                .unwrap();
            if cancel {
                assert!(futures_util::poll!(body.frame()).is_pending());
            } else {
                assert!(matches!(
                    body.frame().await,
                    Some(Err(crate::Error::Timeout(_)))
                ));
            }
            drop(body);
            assert_eq!(semaphore.available_permits(), 1);
            assert_eq!(
                *finished.lock().unwrap(),
                Some(if cancel {
                    Phase::Cancelled
                } else {
                    Phase::Failed
                })
            );
        }
    }

    #[tokio::test]
    async fn fixed_length_response_completes_without_an_eof_poll() {
        let (life, semaphore, finished) = lifecycle();
        let mut body = json_body(Bytes::from_static(b"hello"), None, life);
        let mut output = body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .ok()
            .unwrap();
        drop(body);
        assert_eq!(semaphore.available_permits(), 0);
        let count = output.remaining();
        output.advance(count);
        drop(output);
        assert_eq!(semaphore.available_permits(), 1);
        assert_eq!(*finished.lock().unwrap(), Some(Phase::Completed));
    }
    #[tokio::test]
    async fn partially_written_response_keeps_admission_and_cancels() {
        let (life, semaphore, finished) = lifecycle();
        let mut body = json_body(Bytes::from_static(b"hello"), None, life);
        let mut output = body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .ok()
            .unwrap();
        drop(body);
        output.advance(1);
        assert_eq!(semaphore.available_permits(), 0);
        assert!(finished.lock().unwrap().is_none());
        drop(output);
        assert_eq!(semaphore.available_permits(), 1);
        assert_eq!(*finished.lock().unwrap(), Some(Phase::Cancelled));
    }
    #[test]
    fn unpolled_response_is_cancelled_but_empty_response_completes() {
        for (output, expected) in [
            (Bytes::from_static(b"hello"), Phase::Cancelled),
            (Bytes::new(), Phase::Completed),
        ] {
            let (life, semaphore, finished) = lifecycle();
            drop(json_body(output, None, life));
            assert_eq!(semaphore.available_permits(), 1);
            assert_eq!(*finished.lock().unwrap(), Some(expected));
        }
    }
}

#[cfg(test)]
mod event_batch_tests {
    use super::*;

    fn flatten(output: &mut Output) -> Bytes {
        output.copy_to_bytes(output.remaining())
    }

    #[test]
    fn ready_events_are_coalesced_with_bounded_frames_and_identical_bytes() {
        let mut events: Vec<_> = (0..1024)
            .map(|index| Event::data(Bytes::from(format!("{index}:{}\n你好", "x".repeat(256)))))
            .collect();
        let capacity = events.capacity();
        let expected: Vec<u8> = events
            .iter()
            .flat_map(|event| event.encode().unwrap().into_iter().flatten())
            .collect();
        let mut actual = Vec::new();
        let mut count = 0;
        for output in event_batches(&mut events) {
            let mut output = output.unwrap();
            assert!(output.remaining() <= MAX_SSE_BATCH_BYTES);
            let bytes = flatten(&mut output);
            assert!(bytes.starts_with(b"data: "));
            assert!(bytes.ends_with(b"\n\n"));
            actual.extend_from_slice(&bytes);
            count += 1;
        }
        assert_eq!(actual, expected);
        assert!(
            count < 16,
            "a ready batch should not emit one frame per event"
        );
        assert!(events.is_empty());
        assert_eq!(events.capacity(), capacity);
    }

    #[test]
    fn single_and_oversized_events_preserve_shared_payloads() {
        for with_tail in [false, true] {
            let payload = Bytes::from(vec![b'x'; MAX_SSE_BATCH_BYTES * 2]);
            let pointer = payload.as_ptr();
            let mut events = vec![Event::data(payload)];
            if with_tail {
                events.push(Event::data("tail"));
            }
            let mut batches = event_batches(&mut events);
            let mut output = batches.next().unwrap().unwrap();
            output.advance(b"data: ".len());
            assert_eq!(
                output.chunk().as_ptr(),
                pointer,
                "do not copy a single large event"
            );
            if with_tail {
                let mut tail = batches.next().unwrap().unwrap();
                assert_eq!(flatten(&mut tail), "data: tail\n\n");
            }
            assert!(batches.next().is_none());
        }
    }

    #[test]
    fn exact_size_boundary_does_not_split_sse_events() {
        let mut events = vec![
            Event::data(Bytes::from(vec![b'x'; MAX_SSE_BATCH_BYTES - 8])),
            Event::data("a"),
            Event::data("b"),
        ];
        let lengths: Vec<_> = event_batches(&mut events)
            .map(|output| output.unwrap().remaining())
            .collect();
        assert_eq!(lengths, [MAX_SSE_BATCH_BYTES, 18]);
    }

    #[test]
    fn cancellation_discards_unconsumed_events_and_errors_are_terminal() {
        let mut events = vec![
            Event::data(Bytes::from(vec![b'x'; MAX_SSE_BATCH_BYTES])),
            Event::data("pending"),
        ];
        let mut batches = event_batches(&mut events);
        assert!(batches.next().unwrap().is_ok());
        drop(batches);
        assert!(events.is_empty());

        let mut events = vec![
            Event::data("ready"),
            Event {
                id: Some("bad\nid".into()),
                ..Event::default()
            },
        ];
        let mut batches = event_batches(&mut events);
        assert!(batches.next().unwrap().is_err());
        assert!(batches.next().is_none());
        drop(batches);
        assert!(events.is_empty());
    }
}

/// Opaque unknown-length response: no prefetch, bounded pull-based forwarding.
/// The stream and all outstanding output frames share one completion guard.
/// EOF alone is not completion while the caller still holds unconsumed bytes.
pub(super) fn raw_unknown_length(
    response: super::transport::UpstreamResponse,
    life: Lifecycle,
    max: usize,
    read_budget: Option<std::time::Duration>,
    stream_limits: Option<(std::time::Duration, std::time::Duration)>,
) -> WireBody {
    use futures_util::StreamExt;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let observe = life.observation.is_some();
    let shared = Arc::new(UnknownLengthLifetime {
        life: std::sync::Mutex::new(life),
        produced: AtomicBool::new(false),
        discarded: AtomicBool::new(false),
    });
    frames(async_stream::try_stream! {
        let mut upstream = response.bytes_stream();
        let mut total = 0usize;
        let mut remaining = read_budget;
        let deadline = stream_limits.map(|(_, total)| tokio::time::Instant::now() + total);
        loop {
            let wait = stream_limits.map(|(idle, _)| {
                idle.min(deadline.expect("stream deadline").saturating_duration_since(tokio::time::Instant::now()))
            }).or(remaining);
            let next = if let Some(budget) = wait {
                let start = tokio::time::Instant::now();
                let next = tokio::time::timeout(budget, upstream.next()).await;
                remaining = remaining.map(|v| v.saturating_sub(start.elapsed()));
                next
            } else {
                Ok(upstream.next().await)
            };
            match next {
                Ok(Some(Ok(bytes))) => {
                    total = total.saturating_add(bytes.len());
                    if total > max {
                        shared.fail()?;
                        Err::<(), crate::Error>(crate::Error::UpstreamLimit("upstream response bytes"))?;
                    }
                    if bytes.is_empty() { continue; }
                    if observe { shared.chunk(bytes.len()); }
                    let mut output = Output::from(bytes);
                    output.lifetime = Some(OutputLifetime::UnknownLength { shared: shared.clone(), consumed: false });
                    yield Frame::data(output);
                }
                Ok(None) => {
                    shared.produced.store(true, Ordering::Release);
                    break;
                }
                error => {
                    shared.fail()?;
                    let error = if error.is_err() { crate::Error::Timeout("upstream response body") }
                        else { crate::Error::Protocol("incomplete upstream response body".into()) };
                    Err::<(), _>(error)?;
                }
            }
        }
    })
}

/// Preserve the original frame/lifecycle ownership while stopping long HTTP/SSE on revocation.
pub(super) fn delegated_body(
    mut body: WireBody,
    stop: tokio_util::sync::CancellationToken,
) -> WireBody {
    frames(async_stream::try_stream! {
        loop {
            let next=tokio::select! {biased;_=stop.cancelled()=>Err(crate::Error::Protocol("delegation expired or revoked".into())),frame=body.frame()=>Ok(frame)}?;
            match next {Some(frame)=>yield frame?,None=>break,}
        }
    })
}
