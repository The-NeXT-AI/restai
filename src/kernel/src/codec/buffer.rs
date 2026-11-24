//! Bounded reusable mutable buffers and reference-counted immutable buffer chains.
//! Unlike a C arena, Rust drops each request's ownership graph on every exit path.
use bytes::{Buf, Bytes, BytesMut};
use std::io::IoSlice;
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub struct BufferPool {
    free: Mutex<Vec<BytesMut>>,
    chunk_size: usize,
    max_cached: usize,
}
impl BufferPool {
    pub fn new(chunk_size: usize, max_cached: usize) -> Arc<Self> {
        Arc::new(Self {
            free: Mutex::new(Vec::new()),
            chunk_size,
            max_cached,
        })
    }
    pub fn checkout(self: &Arc<Self>) -> BufferLease {
        let data = self
            .free
            .lock()
            .expect("buffer pool poisoned")
            .pop()
            .unwrap_or_else(|| BytesMut::with_capacity(self.chunk_size));
        BufferLease {
            data: Some(data),
            pool: self.clone(),
        }
    }
    fn recycle(&self, mut b: BytesMut) {
        // Oversized request allocations must not permanently enlarge worker RSS.
        if b.capacity() > self.chunk_size.saturating_mul(2) {
            return;
        }
        b.clear();
        let mut free = self.free.lock().expect("buffer pool poisoned");
        if free.len() < self.max_cached {
            free.push(b);
        }
    }
    pub fn cached(&self) -> usize {
        self.free.lock().expect("buffer pool poisoned").len()
    }
}
pub struct BufferLease {
    data: Option<BytesMut>,
    pool: Arc<BufferPool>,
}
impl BufferLease {
    pub fn data_mut(&mut self) -> &mut BytesMut {
        self.data.as_mut().expect("live lease")
    }
    pub fn freeze(mut self) -> PooledBytes {
        PooledBytes {
            bytes: self.data.take().expect("live lease").freeze(),
            pool: self.pool.clone(),
        }
    }
}
impl Drop for BufferLease {
    fn drop(&mut self) {
        if let Some(data) = self.data.take() {
            self.pool.recycle(data);
        }
    }
}
pub struct PooledBytes {
    bytes: Bytes,
    pool: Arc<BufferPool>,
}
impl PooledBytes {
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}
impl Drop for PooledBytes {
    fn drop(&mut self) {
        // Never mutate a slab still referenced by an HTTP body or plugin.
        if let Ok(data) = std::mem::take(&mut self.bytes).try_into_mut() {
            self.pool.recycle(data);
        }
    }
}
#[derive(Debug, Default)]
pub struct BufferChain {
    segments: smallvec::SmallVec<[Bytes; 8]>,
    front: usize,
    remaining: usize,
}
impl BufferChain {
    /// Borrow the remaining segments without flattening or changing ownership.
    pub fn segments(&self) -> impl Iterator<Item = &[u8]> {
        self.segments[self.front..].iter().map(Bytes::as_ref)
    }

    /// Share only the remaining byte storage, without retaining transport guards.
    pub fn shared_segments(&self) -> impl Iterator<Item = Bytes> + '_ {
        self.segments[self.front..].iter().cloned()
    }

    pub fn push(&mut self, bytes: Bytes) {
        if !bytes.is_empty() {
            if self.front != 0 {
                self.segments.drain(..self.front);
                self.front = 0;
            }
            self.remaining += bytes.len();
            self.segments.push(bytes);
        }
    }
    pub fn len(&self) -> usize {
        self.segments.len() - self.front
    }
    pub fn is_empty(&self) -> bool {
        self.remaining == 0
    }
    pub fn byte_len(&self) -> usize {
        self.remaining
    }
}
// Keep a whole SSE event in one HTTP frame without flattening its payload.
impl Buf for BufferChain {
    #[inline]
    fn remaining(&self) -> usize {
        self.remaining
    }
    #[inline]
    fn chunk(&self) -> &[u8] {
        self.segments.get(self.front).map_or(&[], Bytes::as_ref)
    }
    fn advance(&mut self, mut count: usize) {
        assert!(
            count <= self.remaining,
            "buffer chain advance beyond remaining bytes"
        );
        self.remaining -= count;
        while count != 0 {
            let segment = &mut self.segments[self.front];
            let consumed = count.min(segment.len());
            segment.advance(consumed);
            count -= consumed;
            if segment.is_empty() {
                // Release consumed backing storage, even if the tail is stalled.
                *segment = Bytes::new();
                self.front += 1;
            }
        }
    }
    fn chunks_vectored<'a>(&'a self, dst: &mut [IoSlice<'a>]) -> usize {
        let segments = &self.segments[self.front..];
        let count = dst.len().min(segments.len());
        for (slot, segment) in dst.iter_mut().zip(segments) {
            *slot = IoSlice::new(segment);
        }
        count
    }
}
impl From<Bytes> for BufferChain {
    fn from(bytes: Bytes) -> Self {
        let mut chain = Self::default();
        chain.push(bytes);
        chain
    }
}
impl IntoIterator for BufferChain {
    type Item = Bytes;
    type IntoIter = smallvec::IntoIter<[Bytes; 8]>;
    fn into_iter(mut self) -> Self::IntoIter {
        self.segments.drain(..self.front);
        self.segments.into_iter()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recycles_and_does_not_alias_live_bytes() {
        let pool = BufferPool::new(1024, 1);
        let mut b = pool.checkout();
        b.data_mut().extend_from_slice(b"hello");
        let p = b.freeze();
        let clone = p.bytes().clone();
        drop(p);
        assert_eq!(pool.cached(), 0);
        assert_eq!(clone, "hello");
        drop(pool.checkout());
        assert_eq!(pool.cached(), 1);
        drop(pool.checkout());
        assert_eq!(pool.cached(), 1);
    }
    #[test]
    fn oversized_buffers_are_not_cached() {
        let pool = BufferPool::new(8, 1);
        let mut b = pool.checkout();
        b.data_mut().resize(1000, 0);
        drop(b);
        assert_eq!(pool.cached(), 0);
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    #[test]
    fn unique_frozen_storage_returns_to_pool() {
        let pool = BufferPool::new(1024, 1);
        let mut lease = pool.checkout();
        lease.data_mut().extend_from_slice(b"hello");
        let ptr = lease.data_mut().as_ptr();
        let frozen = lease.freeze();
        drop(frozen);
        assert_eq!(pool.cached(), 1);
        let mut next = pool.checkout();
        assert_eq!(next.data_mut().as_ptr(), ptr);
        assert!(next.data_mut().is_empty());
    }
}

#[cfg(test)]
mod chain_tests {
    use super::*;
    use crate::sse::Event;

    #[test]
    fn vectored_chain_preserves_payload_storage_and_partial_cursor() {
        let payload = Bytes::from(String::from("hello"));
        let event = Event::data(payload.clone());
        let mut chain = event.encode().unwrap();
        let mut slices = [IoSlice::new(&[]); 8];
        assert_eq!(chain.chunks_vectored(&mut slices), 4);
        assert_eq!(slices[1].as_ptr(), payload.as_ptr());
        assert_eq!(chain.byte_len(), event.encoded_len().unwrap());
        assert_eq!(chain.chunks_vectored(&mut []), 0);
        chain.advance(7);
        assert_eq!(chain.chunk(), b"ello");
        assert_eq!(chain.len(), 3);
        assert_eq!(chain.byte_len(), 6);
        assert_eq!(chain.copy_to_bytes(6), b"ello\n\n".as_slice());
        assert!(chain.is_empty());
        assert_eq!(chain.chunk(), b"");
        let mut slices = [IoSlice::new(&[]); 8];
        assert_eq!(chain.chunks_vectored(&mut slices), 0);
        chain.advance(0);
    }
    #[test]
    fn every_cursor_in_spilled_multiline_chain_matches_flattened_wire() {
        let event = Event {
            event: Some("text".into()),
            id: Some("7".into()),
            retry: Some(20),
            comments: vec!["keepalive".into()],
            ..Event::data(Bytes::from("hello\n".repeat(32)))
        };
        let expected: Vec<u8> = event.encode().unwrap().into_iter().flatten().collect();
        for count in 0..=expected.len() {
            let mut chain = event.encode().unwrap();
            assert!(chain.len() > 8);
            chain.advance(count);
            assert_eq!(chain.remaining(), expected.len() - count);
            let mut slices = [IoSlice::new(&[]); 256];
            let n = chain.chunks_vectored(&mut slices);
            let actual: Vec<u8> = slices[..n].iter().flat_map(|s| s.iter().copied()).collect();
            assert_eq!(actual, expected[count..]);
            let actual: Vec<u8> = chain.into_iter().flatten().collect();
            assert_eq!(actual, expected[count..]);
        }
    }
    #[test]
    fn appending_to_partially_and_fully_consumed_chains_keeps_only_live_bytes() {
        let mut chain = BufferChain::default();
        chain.push(Bytes::from_static(b"ab"));
        chain.push(Bytes::from_static(b"cd"));
        chain.advance(3);
        chain.push(Bytes::from_static(b"ef"));
        assert_eq!(chain.len(), 2);
        assert_eq!(chain.copy_to_bytes(3), b"def".as_slice());
        chain.push(Bytes::from_static(b"gh"));
        assert_eq!(chain.len(), 1);
        assert_eq!(chain.copy_to_bytes(2), b"gh".as_slice());
    }
    #[test]
    #[should_panic(expected = "buffer chain advance beyond remaining bytes")]
    fn advancing_beyond_remaining_panics() {
        BufferChain::default().advance(1);
    }
}
