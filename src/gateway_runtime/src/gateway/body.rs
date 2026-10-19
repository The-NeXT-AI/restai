use crate::Error;
use crate::{
    gateway::engine::body::{BridgeLifetime, Output, WireBody},
    integrations::control::RequestLease,
};
use bytes::{Buf, Bytes};
use http_body::{Body, Frame, SizeHint};
use std::{
    collections::VecDeque,
    future::Future,
    io::IoSlice,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio_util::sync::CancellationToken;

/// Native body with opaque scatter/gather data. Do not discard its ownership
/// guard while adapting it to another transport; use into_bytes_body instead.
pub struct GatewayBody {
    inner: Option<WireBody>,
    lease: Option<Arc<RequestLease>>,
    stop: CancellationToken,
    cancelled: Pin<Box<dyn Future<Output = ()> + Send>>,
}
pub struct GatewayData {
    output: Output,
    lease: Option<Arc<RequestLease>>,
}
impl Buf for GatewayData {
    fn remaining(&self) -> usize {
        self.output.remaining()
    }
    fn chunk(&self) -> &[u8] {
        self.output.chunk()
    }
    fn advance(&mut self, n: usize) {
        self.output.advance(n);
    }
    fn chunks_vectored<'a>(&'a self, dst: &mut [IoSlice<'a>]) -> usize {
        self.output.chunks_vectored(dst)
    }
}
impl GatewayBody {
    pub(crate) fn new(
        inner: WireBody,
        lease: Option<Arc<RequestLease>>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            inner: Some(inner),
            lease,
            cancelled: Box::pin(stop.clone().cancelled_owned()),
            stop,
        }
    }
    pub fn into_bytes_body(self) -> BytesBody {
        BytesBody {
            inner: self,
            pending: VecDeque::new(),
            pending_lifetime: None,
        }
    }
}
impl Body for GatewayBody {
    type Data = GatewayData;
    type Error = Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<GatewayData>, Error>>> {
        let this = self.get_mut();
        if this.inner.is_none() {
            return Poll::Ready(None);
        }
        if this.cancelled.as_mut().poll(cx).is_ready() {
            this.inner.take();
            this.lease.take();
            return Poll::Ready(Some(Err(Error::Protocol("embed request cancelled".into()))));
        }
        let result = Pin::new(this.inner.as_mut().expect("body present")).poll_frame(cx);
        match result {
            Poll::Ready(Some(Ok(frame))) => {
                Poll::Ready(Some(Ok(frame.map_data(|output| GatewayData {
                    output,
                    lease: this.lease.clone(),
                }))))
            }
            Poll::Ready(None) => {
                this.inner.take();
                this.lease.take();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(error))) => {
                this.inner.take();
                this.lease.take();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(Body::is_end_stream)
    }
    fn size_hint(&self) -> SizeHint {
        self.inner
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), Body::size_hint)
    }
}
/// Bytes compatibility body. Preserves Bytes ownership and bounded pull-based
/// backpressure, but cannot attest to socket delivery or per-byte consumption.
pub struct BytesBody {
    inner: GatewayBody,
    pending: VecDeque<Bytes>,
    pending_lifetime: Option<Arc<BridgeLifetime>>,
}
struct OwnedChunk {
    bytes: Bytes,
    _lifetime: Option<Arc<BridgeLifetime>>,
    _lease: Option<Arc<RequestLease>>,
}
impl AsRef<[u8]> for OwnedChunk {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
impl BytesBody {
    fn pop(&mut self) -> Option<Bytes> {
        let bytes = self.pending.pop_front()?;
        if self.pending.is_empty()
            && let Some(lifetime) = self.pending_lifetime.take()
        {
            lifetime.produced();
        }
        Some(bytes)
    }
}
impl Body for BytesBody {
    type Data = Bytes;
    type Error = Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        let this = self.get_mut();
        if this.inner.stop.is_cancelled() {
            this.pending.clear();
            this.pending_lifetime.take();
            return Pin::new(&mut this.inner)
                .poll_frame(cx)
                .map(|r| r.map(|r| r.map(|frame| frame.map_data(|_| Bytes::new()))));
        }
        if let Some(bytes) = this.pop() {
            return Poll::Ready(Some(Ok(Frame::data(bytes))));
        }
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                Ok(data) => {
                    let (segments, lifetime) = data.output.into_bridge();
                    this.pending_lifetime = lifetime.clone();
                    for bytes in segments {
                        this.pending.push_back(Bytes::from_owner(OwnedChunk {
                            bytes,
                            _lifetime: lifetime.clone(),
                            _lease: data.lease.clone(),
                        }));
                    }
                    if let Some(bytes) = this.pop() {
                        Poll::Ready(Some(Ok(Frame::data(bytes))))
                    } else {
                        if let Some(lifetime) = this.pending_lifetime.take() {
                            lifetime.produced();
                        }
                        Poll::Ready(Some(Ok(Frame::data(Bytes::new()))))
                    }
                }
                Err(frame) => {
                    Poll::Ready(Some(Ok(frame.map_data(|_| unreachable!("non-data frame")))))
                }
            },
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
    fn is_end_stream(&self) -> bool {
        self.pending.is_empty() && self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        let pending: u64 = self.pending.iter().map(|b| b.len() as u64).sum();
        let inner = self.inner.size_hint();
        let mut hint = SizeHint::new();
        hint.set_lower(inner.lower().saturating_add(pending));
        if let Some(upper) = inner.upper().and_then(|n| n.checked_add(pending)) {
            hint.set_upper(upper);
        }
        hint
    }
}
