//! Native S3-compatible media storage. Disabled unless explicitly configured.
mod config;
mod reference;
mod signing;
mod transfer;
use crate::{Error, Result, config::secrets::ResolvedSecrets};
pub use config::S3Config;
use http::HeaderMap;
pub(crate) use reference::AudioReference;
use reqwest::{Method, Url};
use serde_json::Value;
use signing::Credentials;
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
pub(crate) struct Store {
    pub config: S3Config,
    credentials: Credentials,
    pub client: reqwest::Client,
    ticket_key: ring::hmac::Key,
    ca_pem: Option<Vec<u8>>,
    connect_timeout_secs: u64,
}
impl Store {
    pub fn prepare(
        config: &S3Config,
        secrets: &ResolvedSecrets,
        previous: Option<&Arc<Self>>,
        gateway: &crate::config::Config,
    ) -> Result<Arc<Self>> {
        let credentials = Credentials {
            id: secrets.get(&config.access_key_id_secret)?,
            secret: secrets.get(&config.secret_access_key_secret)?,
            token: config
                .session_token_secret
                .as_deref()
                .map(|r| secrets.get(r))
                .transpose()?,
        };
        if credentials.id.len() > 256
            || !credentials
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || credentials.secret.len() < 8
            || credentials.secret.len() > 4096
            || credentials.token.as_ref().is_some_and(|t| t.len() > 16384)
        {
            return Err(Error::Config("invalid S3 credentials".into()));
        }
        let ca_pem = gateway
            .upstream_ca_file
            .as_ref()
            .map(std::fs::read)
            .transpose()?;
        if let Some(old) = previous.filter(|s| {
            s.config == *config
                && s.credentials == credentials
                && s.ca_pem == ca_pem
                && s.connect_timeout_secs == gateway.connect_timeout_secs
        }) {
            return Ok(old.clone());
        }
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(gateway.connect_timeout_secs))
            .timeout(Duration::from_secs(config.io_timeout_secs))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true);
        if let Some(pem) = &ca_pem {
            for cert in reqwest::Certificate::from_pem_bundle(pem)
                .map_err(|_| Error::Config("invalid S3 CA bundle".into()))?
            {
                builder = builder.add_root_certificate(cert);
            }
        }
        let context = format!(
            "restai:s3:audio-reference:v1\n{}\n{}\n{}\n{}\n{}",
            config.endpoint, config.bucket, config.region, config.prefix, credentials.id
        );
        let master = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, credentials.secret.as_bytes());
        let ticket_key = ring::hmac::Key::new(
            ring::hmac::HMAC_SHA256,
            ring::hmac::sign(&master, context.as_bytes()).as_ref(),
        );
        Ok(Arc::new(Self {
            config: config.clone(),
            credentials,
            client: builder
                .build()
                .map_err(|_| Error::Config("cannot build S3 client".into()))?,
            ticket_key,
            ca_pem,
            connect_timeout_secs: gateway.connect_timeout_secs,
        }))
    }
    pub fn object_url(&self, key: &str) -> Result<Url> {
        self.object_url_at(&self.config.endpoint, key)
    }
    pub(super) fn public_object_url(&self, key: &str) -> Result<Url> {
        self.object_url_at(
            self.config
                .public_endpoint
                .as_deref()
                .unwrap_or(&self.config.endpoint),
            key,
        )
    }
    fn object_url_at(&self, endpoint: &str, key: &str) -> Result<Url> {
        if key.is_empty()
            || key.starts_with('/')
            || key
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return Err(Error::Invalid("invalid S3 object key".into()));
        }
        let mut url = Url::parse(endpoint).expect("validated S3 origin");
        if self.config.path_style {
            url.set_path(&format!(
                "/{}/{}",
                self.config.bucket,
                signing::encode(key, true)
            ));
        } else {
            let host = format!(
                "{}.{}",
                self.config.bucket,
                url.host_str().expect("S3 host")
            );
            url.set_host(Some(&host))
                .map_err(|_| Error::Config("invalid S3 virtual host".into()))?;
            url.set_path(&format!("/{}", signing::encode(key, true)));
        }
        Ok(url)
    }
    pub fn object_key(&self, tenant: Option<u64>, kind: &str, extension: &str) -> Result<String> {
        use ring::rand::SecureRandom;
        let mut nonce = [0u8; 16];
        ring::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| Error::Protocol("S3 object nonce unavailable".into()))?;
        let namespace = tenant.map_or_else(|| "host".into(), |t| format!("tenant-{t}"));
        Ok(format!(
            "{}/{namespace}/{kind}/{}.{extension}",
            self.config.prefix,
            signing::hex(&nonce)
        ))
    }
    pub fn request(
        &self,
        method: Method,
        key: &str,
        query: Vec<(String, String)>,
        mut headers: HeaderMap,
        payload: Option<&[u8]>,
    ) -> Result<reqwest::RequestBuilder> {
        let mut url = self.object_url(key)?;
        if !query.is_empty() {
            signing::set_query(&mut url, query);
        }
        signing::authorize(
            &self.credentials,
            &self.config.region,
            method.as_str(),
            &url,
            &mut headers,
            payload,
            SystemTime::now(),
        )?;
        Ok(self.client.request(method, url).headers(headers))
    }
    pub fn download(&self, key: &str, size: u64, content_type: &str) -> Result<Value> {
        let now = SystemTime::now();
        let url = signing::presign(
            &self.credentials,
            &self.config.region,
            "GET",
            self.public_object_url(key)?,
            &HeaderMap::new(),
            self.config.download_ttl_secs,
            now,
        )?;
        Ok(
            serde_json::json!({"object":"media.asset","storage":"s3","uri":format!("s3://{}/{key}",self.config.bucket),"download_url":url,"content_type":content_type,"size":size,"expires_at":epoch(now)?.saturating_add(self.config.download_ttl_secs)}),
        )
    }
}
fn epoch(now: SystemTime) -> Result<u64> {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map(|t| t.as_secs())
        .map_err(|_| Error::Config("invalid S3 clock".into()))
}

pub(crate) fn random_id() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut nonce = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| Error::Protocol("media nonce unavailable".into()))?;
    Ok(signing::hex(&nonce))
}

#[cfg(test)]
mod tests;
