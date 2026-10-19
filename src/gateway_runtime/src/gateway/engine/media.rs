//! S3 media orchestration reuses the request's auth, admission and lifecycle.
use super::*;
use crate::storage::{AudioReference, Store};
use serde::Deserialize;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileReference {
    object: String,
}
pub(super) struct Audio {
    reference: AudioReference,
    prefix: Bytes,
    suffix: Bytes,
    length: u64,
    boundary: String,
}
impl Audio {
    pub fn prepare(store: &Store, bytes: &[u8], model: &str, tenant: Option<u64>) -> Result<Self> {
        let mut input: Value = crate::json::from_slice(bytes)?;
        let map = input
            .as_object_mut()
            .ok_or_else(|| Error::Invalid("S3 audio request must be object".into()))?;
        let file: FileReference = serde_json::from_value(
            map.remove("file")
                .ok_or_else(|| Error::Invalid("S3 audio requires file.object".into()))?,
        )
        .map_err(|_| {
            Error::Invalid("S3 audio file must contain only its object reference".into())
        })?;
        let reference = store.audio_reference(&file.object, tenant)?;
        map.remove("model");
        let boundary = format!("restai-{}", crate::storage::random_id()?);
        let mut prefix = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        );
        for (name, value) in map {
            let text = match name.as_str() {
                "language" | "prompt" | "response_format" => value
                    .as_str()
                    .ok_or_else(|| Error::Invalid("audio string parameter expected".into()))?
                    .to_owned(),
                "temperature" => {
                    if !value.is_number() {
                        return Err(Error::Invalid("audio temperature must be number".into()));
                    }
                    value.to_string()
                }
                "stream" => {
                    if !value.is_boolean() {
                        return Err(Error::Invalid("audio stream must be boolean".into()));
                    }
                    value.to_string()
                }
                "chunking_strategy" => value
                    .as_str()
                    .ok_or_else(|| {
                        Error::Unsupported(
                            "structured chunking_strategy needs an explicit multipart mapper"
                                .into(),
                        )
                    })?
                    .into(),
                "timestamp_granularities" => {
                    let values = value.as_array().ok_or_else(|| {
                        Error::Invalid("timestamp granularities must be array".into())
                    })?;
                    for value in values {
                        let value = value
                            .as_str()
                            .filter(|s| matches!(*s, "word" | "segment"))
                            .ok_or_else(|| Error::Invalid("audio timestamp granularity".into()))?;
                        prefix.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"timestamp_granularities[]\"\r\n\r\n{value}\r\n"));
                    }
                    continue;
                }
                _ => return Err(Error::Unsupported("unmapped S3 audio parameter".into())),
            };
            if text.contains(&boundary) {
                return Err(Error::Invalid(
                    "audio field collides with multipart boundary".into(),
                ));
            }
            prefix.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{text}\r\n"
            ));
        }
        prefix.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",reference.filename,reference.content_type));
        let suffix = Bytes::from(format!("\r\n--{boundary}--\r\n"));
        let length = reference
            .content_length
            .checked_add(prefix.len() as u64)
            .and_then(|n| n.checked_add(suffix.len() as u64))
            .ok_or(Error::Limit("S3 audio multipart bytes"))?;
        Ok(Self {
            reference,
            prefix: Bytes::from(prefix),
            suffix,
            length,
            boundary,
        })
    }
    pub fn admission(&self) -> crate::buffer::BufferChain {
        self.prefix.clone().into()
    }
    pub async fn body(self, store: &Store) -> Result<(reqwest::Body, http::HeaderValue, u64)> {
        let response = store.get_audio(&self.reference).await?;
        let expected = self.reference.content_length;
        let stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes>> + Send>> =
            Box::pin(async_stream::try_stream! {
                yield self.prefix;
                let mut stream=response.bytes_stream();let mut remaining=expected;
                while let Some(chunk)=stream.next().await {
                    let chunk=chunk.map_err(|e|Error::http(e.without_url()))?;
                    if chunk.len()as u64>remaining{Err::<(),Error>(Error::Protocol("S3 audio length mismatch".into()))?;}
                    remaining-=chunk.len()as u64;yield chunk;
                }
                if remaining!=0{Err::<(),Error>(Error::Protocol("truncated S3 audio object".into()))?;}
                yield self.suffix;
            });
        let body = reqwest::Body::wrap_stream(stream);
        Ok((
            body,
            format!("multipart/form-data; boundary={}", self.boundary)
                .parse()
                .expect("ASCII boundary"),
            self.length,
        ))
    }
}
struct UploadGuard {
    store: Arc<Store>,
    key: String,
    id: String,
    resources: Arc<Resources>,
    permit: Option<OwnedSemaphorePermit>,
    committed: bool,
}
impl Drop for UploadGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let Some(permit) = self.permit.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let store = self.store.clone();
        let key = self.key.clone();
        let id = self.id.clone();
        let activity = self
            .resources
            .tasks
            .enter(crate::integrations::tasks::Kind::Drain);
        runtime.spawn(async move {
            let _permit = permit;
            let _activity = activity;
            if !matches!(timeout(Duration::from_secs(5), store.abort_video(&key, &id)).await,Ok(Ok(()))) {
                tracing::warn!("S3 multipart cleanup did not finish; storage lifecycle cleanup remains required");
            }
        });
    }
}
impl PreparedGateway {
    pub(super) fn media_admit(&self, life: &mut Lifecycle) -> Result<Arc<Store>> {
        let store = self
            .media_store
            .as_ref()
            .ok_or_else(|| Error::Config("S3 media storage is not configured".into()))?
            .clone();
        life._scopes.push(
            self.media_admission
                .as_ref()
                .expect("S3 scope")
                .acquire(store.config.max_inflight)?,
        );
        Ok(store)
    }
    pub(super) async fn persist_video(
        self: &Arc<Self>,
        response: transport::UpstreamResponse,
        slot: &mut Option<Lifecycle>,
    ) -> Result<Response<WireBody>> {
        let life = slot.as_mut().expect("media lifecycle");
        let store = self
            .media_store
            .as_ref()
            .expect("validated S3 video binding")
            .clone();
        let mime = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        let extension = match mime.as_str() {
            "video/mp4" => "mp4",
            "video/webm" => "webm",
            "video/quicktime" => "mov",
            _ => {
                return Err(Error::Protocol(
                    "video content endpoint did not return a supported video MIME".into(),
                ));
            }
        };
        let declared = response.content_length();
        if declared.is_some_and(|n| n > store.config.max_video_bytes) {
            return Err(Error::UpstreamLimit("S3 video bytes"));
        }
        let tenant = life.access.as_ref().map(|a| a.identity().0);
        let key = store.object_key(tenant, "video", extension)?;
        let permit = self
            .resources
            .drains
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        // Reserve the encoded chunk budget before starting a paid multipart upload.
        let mut budget = self.resources.bodies.lease();
        budget.resize(store.config.part_bytes)?;
        let id = store.start_video(&key, &mime).await?;
        let mut guard = UploadGuard {
            store: store.clone(),
            key: key.clone(),
            id,
            resources: self.resources.clone(),
            permit: Some(permit),
            committed: false,
        };
        let mut parts = Vec::new();
        let mut buffer = bytes::BytesMut::with_capacity(store.config.part_bytes);
        let mut total = 0u64;
        let mut upstream = response.bytes_stream();
        timeout(Duration::from_secs(store.config.io_timeout_secs), async {
            while let Some(chunk) = upstream.next().await {
                let mut chunk = chunk.map_err(|e| Error::http(e.without_url()))?;
                total = total
                    .checked_add(chunk.len() as u64)
                    .ok_or(Error::UpstreamLimit("S3 video bytes"))?;
                if total > store.config.max_video_bytes || declared.is_some_and(|n| total > n) {
                    return Err(Error::UpstreamLimit("S3 video bytes"));
                }
                if let Some(o) = &mut life.observation {
                    o.chunk(chunk.len(), false);
                }
                while !chunk.is_empty() {
                    let n = chunk.len().min(store.config.part_bytes - buffer.len());
                    buffer.extend_from_slice(&chunk[..n]);
                    chunk = chunk.slice(n..);
                    if buffer.len() == store.config.part_bytes {
                        if parts.len() >= 10000 {
                            return Err(Error::UpstreamLimit("S3 multipart part count"));
                        }
                        parts.push(
                            store
                                .put_part(
                                    &key,
                                    &guard.id,
                                    parts.len() as u32 + 1,
                                    buffer.split().freeze(),
                                )
                                .await?,
                        );
                    }
                }
            }
            if total == 0 || declared.is_some_and(|n| total != n) {
                return Err(Error::Protocol("empty/truncated video content".into()));
            }
            if !buffer.is_empty() {
                parts.push(
                    store
                        .put_part(
                            &key,
                            &guard.id,
                            parts.len() as u32 + 1,
                            buffer.split().freeze(),
                        )
                        .await?,
                );
            }
            store.complete_video(&key, &guard.id, &parts).await
        })
        .await
        .map_err(|_| Error::Timeout("S3 video transfer"))??;
        guard.committed = true;
        drop(guard);
        drop(buffer);
        drop(budget);
        let value = store.download(&key, total, &mime)?;
        let output = Bytes::from(crate::json::to_vec(&value)?);
        if output.len() > self.config.max_response_bytes {
            return Err(Error::UpstreamLimit("S3 download link response bytes"));
        }
        life._body_budget.resize(output.len())?;
        life.ctx.state.advance(Phase::Streaming)?;
        let id = life.ctx.id;
        Ok(Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::CONTENT_LENGTH, output.len())
            .header("x-request-id", id.to_string())
            .body(json_body(
                output,
                None,
                slot.take().expect("media lifecycle"),
            ))
            .expect("media response headers"))
    }
}
