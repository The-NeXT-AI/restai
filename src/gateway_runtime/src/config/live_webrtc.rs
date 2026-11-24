//! Server-owned GPT-Live WebRTC signaling and short-lived client credentials.
use super::Config;
use crate::{Error, Result};
use serde::Deserialize;

pub(crate) const SECRETS_PATH: &str = "/v1/live/client_secrets";
pub(crate) const SESSIONS_PATH: &str = "/v1/live/sessions";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveWebRtcConfig {
    pub model: String,
    pub issuer_key_env: String,
    pub api_key_env: String,
    #[serde(default = "upstream")]
    pub upstream_url: String,
    #[serde(default = "max_ttl")]
    pub max_ttl_secs: u64,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

fn upstream() -> String {
    format!("https://api.openai.com{SESSIONS_PATH}")
}

fn max_ttl() -> u64 {
    300
}

impl LiveWebRtcConfig {
    pub(crate) fn secret_refs(&self) -> [&String; 2] {
        [&self.issuer_key_env, &self.api_key_env]
    }

    pub(super) fn validate(&self, gateway: &Config) -> Result<()> {
        let invalid = |why: &str| Error::Config(why.into());
        if !cfg!(feature = "protocol-openai") {
            return Err(invalid("Live WebRTC requires protocol-openai"));
        }
        if self.model.is_empty()
            || self.model.len() > 256
            || self.model.trim() != self.model
            || self.issuer_key_env.is_empty()
            || self.api_key_env.is_empty()
            || self.issuer_key_env == self.api_key_env
            || !(1..=300).contains(&self.max_ttl_secs)
        {
            return Err(invalid(
                "Live WebRTC requires a model, separate issuer/supplier key references and max_ttl_secs in 1..=300",
            ));
        }
        let url = reqwest::Url::parse(&self.upstream_url)
            .map_err(|_| invalid("invalid Live WebRTC upstream URL"))?;
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.to_canonical().is_loopback())
        });
        if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid(
                "Live WebRTC requires a fixed HTTPS upstream without credentials, query or fragment",
            ));
        }
        if self.allowed_origins.len() > 256
            || self.allowed_origins.iter().any(|origin| {
                !reqwest::Url::parse(origin).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.origin().ascii_serialization() == *origin
                })
            })
        {
            return Err(invalid("Live WebRTC origins must be exact http(s) origins"));
        }
        if gateway.routes.iter().any(|r| {
            r.path == SECRETS_PATH
                || (r.path == SESSIONS_PATH && r.client_protocol != "openai-live")
        }) {
            return Err(invalid("Live WebRTC paths conflict with an existing route"));
        }
        Ok(())
    }
}
