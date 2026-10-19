//! Stateless authenticated object references bind tenant, key, type, size, expiry.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AudioReference {
    pub version: u8,
    pub key: String,
    pub tenant: Option<u64>,
    pub content_type: String,
    pub content_length: u64,
    pub filename: String,
    pub expires_at: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upload {
    content_type: String,
    content_length: u64,
    filename: Option<String>,
}
fn forbidden() -> Error {
    Error::Policy {
        status: http::StatusCode::FORBIDDEN,
        reason: "invalid_media_reference",
        retry_after: None,
    }
}
fn extension(mime: &str) -> Option<&'static str> {
    match mime {
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/flac" => Some("flac"),
        "audio/ogg" => Some("ogg"),
        "audio/webm" => Some("webm"),
        "audio/mp4" => Some("m4a"),
        "audio/aac" => Some("aac"),
        _ => None,
    }
}
impl Store {
    pub fn issue_audio(&self, input: Value, tenant: Option<u64>) -> Result<Value> {
        self.issue_audio_at(input, tenant, SystemTime::now())
    }
    pub(super) fn issue_audio_at(
        &self,
        input: Value,
        tenant: Option<u64>,
        now: SystemTime,
    ) -> Result<Value> {
        let upload: Upload = serde_json::from_value(input).map_err(|_| {
            Error::Invalid(
                "audio upload needs content_type, content_length and optional safe filename".into(),
            )
        })?;
        let ext = extension(&upload.content_type)
            .ok_or_else(|| Error::Unsupported("S3 audio MIME type".into()))?;
        if upload.content_length == 0 || upload.content_length > self.config.max_audio_bytes {
            return Err(Error::Limit("S3 audio upload bytes"));
        }
        let filename = upload.filename.unwrap_or_else(|| format!("audio.{ext}"));
        if filename.is_empty()
            || filename.len() > 256
            || !filename
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b' '))
            || filename == "."
            || filename == ".."
        {
            return Err(Error::Invalid("unsafe audio upload filename".into()));
        }
        let key = self.object_key(tenant, "audio", ext)?;
        let seconds = epoch(now)?;
        let reference = AudioReference {
            version: 1,
            key: key.clone(),
            tenant,
            content_type: upload.content_type.clone(),
            content_length: upload.content_length,
            filename,
            expires_at: seconds + self.config.reference_ttl_secs,
        };
        let payload = crate::json::to_vec(&reference)?;
        let tag = ring::hmac::sign(&self.ticket_key, &payload);
        let object = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(&payload),
            URL_SAFE_NO_PAD.encode(tag.as_ref())
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            upload.content_type.parse().expect("validated audio MIME"),
        );
        headers.insert(
            "content-length",
            upload
                .content_length
                .to_string()
                .parse()
                .expect("integer header"),
        );
        headers.insert("if-none-match", http::HeaderValue::from_static("*"));
        let url = signing::presign(
            &self.credentials,
            &self.config.region,
            "PUT",
            self.public_object_url(&key)?,
            &headers,
            self.config.upload_ttl_secs,
            now,
        )?;
        Ok(
            serde_json::json!({"object":object,"uri":format!("s3://{}/{key}",self.config.bucket),"upload":{"url":url,"method":"PUT","headers":{"content-type":upload.content_type,"content-length":upload.content_length.to_string(),"if-none-match":"*"}},"expires_at":seconds+self.config.upload_ttl_secs,"object_expires_at":reference.expires_at}),
        )
    }
    pub fn audio_reference(&self, object: &str, tenant: Option<u64>) -> Result<AudioReference> {
        self.audio_reference_at(object, tenant, SystemTime::now())
    }
    pub(super) fn audio_reference_at(
        &self,
        object: &str,
        tenant: Option<u64>,
        now: SystemTime,
    ) -> Result<AudioReference> {
        if object.len() > 4096 {
            return Err(forbidden());
        }
        let (payload, tag) = object.split_once('.').ok_or_else(forbidden)?;
        let payload = URL_SAFE_NO_PAD.decode(payload).map_err(|_| forbidden())?;
        let tag = URL_SAFE_NO_PAD.decode(tag).map_err(|_| forbidden())?;
        ring::hmac::verify(&self.ticket_key, &payload, &tag).map_err(|_| forbidden())?;
        let r: AudioReference = crate::json::from_slice(&payload).map_err(|_| forbidden())?;
        let namespace = tenant.map_or_else(|| "host".into(), |t| format!("tenant-{t}"));
        if r.version != 1
            || r.tenant != tenant
            || r.expires_at <= epoch(now)?
            || r.content_length == 0
            || r.content_length > self.config.max_audio_bytes
            || !r
                .key
                .starts_with(&format!("{}/{namespace}/audio/", self.config.prefix))
            || extension(&r.content_type).is_none()
        {
            return Err(forbidden());
        }
        Ok(r)
    }
}
