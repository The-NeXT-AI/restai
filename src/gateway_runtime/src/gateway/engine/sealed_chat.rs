//! Opt-in sealed chat wire format. Only authenticated, bounded records are
//! emitted. A failed stream never receives an authenticated end marker.
use super::*;
use bytes::Buf;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use std::sync::OnceLock;

pub(super) struct Channel {
    pub(super) key: OnceLock<[u8; 32]>,
    usage: OnceLock<[u8; 16]>,
    observer: Option<Arc<dyn crate::Observer>>,
}

impl crate::Observer for Channel {
    fn reports_enabled(&self) -> bool {
        true
    }
    fn on_finish(&self, context: &RequestContext) {
        if let Some(observer) = &self.observer {
            observer.on_finish(context);
        }
    }
    fn on_report(&self, report: crate::telemetry::RequestReport) {
        if report.usage_complete {
            let counts = [
                report.input_tokens,
                report.output_tokens,
                Some(report.cached_input_tokens.unwrap_or_default()),
                Some(report.cache_creation_input_tokens.unwrap_or_default()),
            ];
            let mut receipt = [0; 16];
            for (i, value) in counts.iter().enumerate() {
                let n = value.and_then(|v| i32::try_from(v).ok()).unwrap_or(-1);
                receipt[4 * i..4 * i + 4].copy_from_slice(&n.to_be_bytes());
            }
            let _ = self.usage.set(receipt);
        }
        if let Some(observer) = &self.observer
            && observer.reports_enabled()
        {
            observer.on_report(report);
        }
    }
}

impl Channel {
    pub(super) fn new(observer: Option<Arc<dyn crate::Observer>>) -> Self {
        Self {
            key: OnceLock::new(),
            usage: OnceLock::new(),
            observer,
        }
    }

    pub(super) fn seal(self: Arc<Self>, response: Response<WireBody>) -> Response<WireBody> {
        // Never relay an inner error body, headers, trailers or provider diagnostics.
        let denied = |status| {
            Response::builder()
                .status(status)
                .body(full(Bytes::new()))
                .unwrap()
        };
        let Some(raw) = self.key.get() else {
            return denied(StatusCode::FORBIDDEN);
        };
        if response.status() != StatusCode::OK {
            return denied(StatusCode::BAD_GATEWAY);
        }
        let Ok(key) = UnboundKey::new(&AES_256_GCM, raw) else {
            return denied(StatusCode::BAD_GATEWAY);
        };
        let key = LessSafeKey::new(key);
        let mut body = response.into_body();
        let mut index = 0u32;
        let records = async_stream::try_stream! {
            while let Some(frame) = body.frame().await {
                if let Ok(mut bytes) = frame?.into_data() {
                    while bytes.has_remaining() {
                        let len = bytes.remaining().min(65536);
                        let data = bytes.copy_to_bytes(len);
                        yield Frame::data(record(&key, &mut index, &data, None)?.into());
                    }
                }
            }
            // Release the lifecycle before reading its aggregate usage report.
            drop(body);
            let receipt = self.usage.get().copied().unwrap_or([0xff;16]);
            yield Frame::data(record(&key, &mut index, &[], Some(receipt))?.into());
        };
        Response::builder()
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CACHE_CONTROL, "no-store")
            .body(frames(records))
            .unwrap()
    }
}

// u32be length (zero means final), final-only four i32be counters,
// ciphertext, 16-byte tag. Authenticate the entire clear prefix as AAD.
// A fresh host-provided key for each admitted request makes the implicit
// sequence number a unique nonce, independent of HTTP chunk boundaries.
fn record(
    key: &LessSafeKey,
    index: &mut u32,
    data: &[u8],
    receipt: Option<[u8; 16]>,
) -> Result<Bytes> {
    let mut iv = [0; 12];
    iv[8..].copy_from_slice(&index.to_be_bytes());
    *index = index
        .checked_add(1)
        .ok_or(Error::Limit("sealed response frames"))?;
    let mut out = Vec::with_capacity(20 + data.len() + if receipt.is_some() { 16 } else { 0 });
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    if let Some(counts) = receipt {
        out.extend_from_slice(&counts);
    }
    let pos = out.len();
    out.extend_from_slice(data);
    let (prefix, payload) = out.split_at_mut(pos);
    let tag = key
        .seal_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::from(prefix), payload)
        .map_err(|_| Error::Invalid("sealed response failed".into()))?;
    out.extend_from_slice(tag.as_ref());
    Ok(out.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sealed_only_strips_provider_headers_and_errors() {
        for (opened, inner_status) in [(false, 200), (true, 500), (true, 200)] {
            let channel = Arc::new(Channel::new(None));
            if opened {
                channel.key.set([9; 32]).unwrap();
            }
            let inner = Response::builder()
                .status(inner_status)
                .header("x-sensitive", "private")
                .body(full(Bytes::from_static(b"provider content")))
                .unwrap();
            let outer = channel.seal(inner);
            assert!(!outer.headers().contains_key("x-sensitive"));
            let status = outer.status();
            let bytes = outer.into_body().collect().await.unwrap().to_bytes();
            if opened && inner_status == 200 {
                assert_eq!(status, 200);
                assert_eq!(bytes.len(), 20 + 16 + 36);
                assert_eq!(&bytes[..4], &16u32.to_be_bytes());
                assert_eq!(&bytes[36..40], &[0; 4]);
                assert!(!bytes.windows(16).any(|w| w == b"provider content"));
            } else {
                assert_ne!(status, 200);
                assert!(bytes.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn broken_inner_stream_has_no_final_record() {
        let channel = Arc::new(Channel::new(None));
        channel.key.set([8; 32]).unwrap();
        let inner = frames(futures_util::stream::iter([
            Ok(Frame::data(Bytes::from_static(b"first").into())),
            Err(Error::Invalid("interrupted".into())),
        ]));
        let mut out = channel.seal(Response::new(inner)).into_body();
        assert!(out.frame().await.unwrap().is_ok());
        assert!(out.frame().await.unwrap().is_err());
        assert!(out.frame().await.is_none());
    }
}
