//! Operator-owned S3 endpoint and explicit media route bindings.
use crate::{
    Error, Result,
    config::Config,
    plugin::Registry,
    protocol::operations::{Format, Operation},
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3Config {
    pub endpoint: String,
    /// Optional browser-visible S3 origin. Must front the same bucket/service.
    pub public_endpoint: Option<String>,
    pub region: String,
    pub bucket: String,
    pub access_key_id_secret: String,
    pub secret_access_key_secret: String,
    pub session_token_secret: Option<String>,
    pub path_style: bool,
    pub prefix: String,
    pub allow_http: bool,
    pub upload_ttl_secs: u64,
    pub download_ttl_secs: u64,
    pub reference_ttl_secs: u64,
    pub max_audio_bytes: u64,
    pub max_video_bytes: u64,
    pub part_bytes: usize,
    pub max_inflight: usize,
    pub io_timeout_secs: u64,
    /// These endpoints accept S3 references, not inline multipart/base64 uploads.
    pub audio_routes: Vec<String>,
    /// GET content is persisted before returning a private presigned S3 link.
    pub video_routes: Vec<String>,
}
impl Default for S3Config {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            public_endpoint: None,
            region: "us-east-1".into(),
            bucket: String::new(),
            access_key_id_secret: String::new(),
            secret_access_key_secret: String::new(),
            session_token_secret: None,
            path_style: true,
            prefix: "restai".into(),
            allow_http: false,
            upload_ttl_secs: 900,
            download_ttl_secs: 900,
            reference_ttl_secs: 86400,
            max_audio_bytes: 64 * 1024 * 1024,
            max_video_bytes: 64 * 1024 * 1024 * 1024,
            part_bytes: 8 * 1024 * 1024,
            max_inflight: 8,
            io_timeout_secs: 300,
            audio_routes: vec![],
            video_routes: vec![],
        }
    }
}
fn invalid(message: &str) -> Error {
    Error::Config(format!("S3: {message}"))
}
impl S3Config {
    pub(crate) fn secret_refs(&self) -> impl Iterator<Item = &str> {
        [
            Some(self.access_key_id_secret.as_str()),
            Some(self.secret_access_key_secret.as_str()),
            self.session_token_secret.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
    pub(crate) fn validate(&self, c: &Config, registry: &Registry) -> Result<()> {
        let url = reqwest::Url::parse(&self.endpoint).map_err(|_| invalid("invalid endpoint"))?;
        if !(url.scheme() == "https" || self.allow_http && url.scheme() == "http")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(invalid(
                "endpoint must be an http(s) origin; HTTP requires allow_http",
            ));
        }
        if let Some(endpoint) = &self.public_endpoint {
            let public =
                reqwest::Url::parse(endpoint).map_err(|_| invalid("invalid public endpoint"))?;
            if !(public.scheme() == "https" || self.allow_http && public.scheme() == "http")
                || public.host_str().is_none()
                || !public.username().is_empty()
                || public.password().is_some()
                || public.query().is_some()
                || public.fragment().is_some()
                || public.path() != "/"
                || !self.path_style
                    && public
                        .host_str()
                        .unwrap()
                        .parse::<std::net::IpAddr>()
                        .is_ok()
            {
                return Err(invalid(
                    "public endpoint must be a credential-free S3 origin with matching addressing style",
                ));
            }
        }
        if !(3..=63).contains(&self.bucket.len())
            || !self
                .bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
            || !self.bucket.as_bytes()[0].is_ascii_alphanumeric()
            || !self.bucket.as_bytes()[self.bucket.len() - 1].is_ascii_alphanumeric()
            || self.bucket.contains("..")
            || self.bucket.parse::<std::net::Ipv4Addr>().is_ok()
        {
            return Err(invalid("invalid DNS-compatible bucket"));
        }
        if !self.path_style
            && (url.host_str().unwrap().parse::<std::net::IpAddr>().is_ok()
                || self.bucket.contains('.'))
        {
            return Err(invalid(
                "virtual-host style requires a DNS endpoint and a dotless bucket",
            ));
        }
        if self.region.is_empty()
            || self.region.len() > 64
            || !self
                .region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid("invalid signing region"));
        }
        if self.prefix.is_empty()
            || self.prefix.len() > 256
            || self.prefix.split('/').any(|p| {
                p.is_empty()
                    || p == "."
                    || p == ".."
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
        {
            return Err(invalid("prefix needs safe nonempty segments"));
        }
        if self.secret_refs().any(str::is_empty) {
            return Err(invalid("credential secret references are required"));
        }
        if !(1..=604800).contains(&self.upload_ttl_secs)
            || !(1..=604800).contains(&self.download_ttl_secs)
            || !(self.upload_ttl_secs..=604800).contains(&self.reference_ttl_secs)
        {
            return Err(invalid(
                "invalid URL/reference lifetime (maximum seven days)",
            ));
        }
        if self.max_audio_bytes == 0
            || self.max_audio_bytes > 5 * 1024 * 1024 * 1024
            || self.max_video_bytes == 0
            || self.max_video_bytes > 64 * 1024 * 1024 * 1024
            || !(5 * 1024 * 1024..=64 * 1024 * 1024).contains(&self.part_bytes)
            || self.max_video_bytes.div_ceil(self.part_bytes as u64) > 10000
            || !(1..=65536).contains(&self.max_inflight)
            || !(1..=86400).contains(&self.io_timeout_secs)
        {
            return Err(invalid("invalid media/part/concurrency/timeout limits"));
        }
        if c.max_buffered_body_bytes < self.part_bytes {
            return Err(invalid("buffer budget must fit at least one video part"));
        }
        let mut seen = std::collections::HashSet::new();
        for (paths, video) in [(&self.audio_routes, false), (&self.video_routes, true)] {
            for path in paths {
                if !seen.insert(path) {
                    return Err(invalid("duplicate media route binding"));
                }
                let route = c
                    .routes
                    .iter()
                    .find(|r| r.path == *path)
                    .ok_or_else(|| invalid("media route binding does not exist"))?;
                if route
                    .upstream_model
                    .as_ref()
                    .is_some_and(|m| m.contains(['\r', '\n', '\0']))
                {
                    return Err(invalid(
                        "media upstream model must not contain control delimiters",
                    ));
                }
                let a = registry
                    .adapter(&route.client_protocol)?
                    .operation()
                    .ok_or_else(|| invalid("media route needs operation adapter"))?;
                let b = registry
                    .adapter(&route.upstream_protocol)?
                    .operation()
                    .ok_or_else(|| invalid("media upstream needs operation adapter"))?;
                if a.format != Format::Openai
                    || b.format != Format::Openai
                    || a.operation != b.operation
                    || if video {
                        a.operation != Operation::VideoContent
                    } else {
                        !matches!(
                            a.operation,
                            Operation::Transcription | Operation::Translation
                        )
                    }
                {
                    return Err(invalid(
                        "bindings support native OpenAI-compatible audio transcription/translation and video content only",
                    ));
                }
            }
        }
        for route in &c.routes {
            if registry
                .adapter(&route.client_protocol)?
                .operation()
                .is_some_and(|s| s.operation == Operation::AudioUpload)
                && (route.client_protocol != route.upstream_protocol || route.api_key_env.is_some())
            {
                return Err(invalid(
                    "upload ticket route is local; no provider credentials/conversion",
                ));
            }
        }
        Ok(())
    }
}
