//! Configuration for one-hop federation between independently operated gateways.
use crate::{Error, Result};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
};

pub(crate) const CHAT: &str = "/v1/chat/completions";
pub(crate) const PREFIX: &str = "/_restai/federation/";
pub(crate) const CATALOG: &str = "/_restai/federation/v1/catalog";
pub(crate) const INFERENCE: &str = "/_restai/federation/v1/chat/completions";
pub(crate) const RESPONSES: &str = "/v1/responses";
pub(crate) const RESPONSES_INFERENCE: &str = "/_restai/federation/v1/responses";
pub(crate) const TUNNEL: &str = "/_restai/federation/v1/tunnel";
pub(crate) const MAX_MODELS: usize = 4096;
pub(crate) const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationConfig {
    pub node_id: String,
    #[serde(default)]
    pub peers: Vec<PeerConfig>,
    #[serde(default = "poll_secs")]
    pub catalog_poll_secs: u64,
    #[serde(default = "stale_secs")]
    pub catalog_max_stale_secs: u64,
    /// Provider codes for manually defined routing deployments.
    #[serde(default)]
    pub deployment_providers: HashMap<String, String>,
    /// Provider code for the legacy fixed chat route, if it has one.
    pub fixed_route_provider: Option<String>,
    /// Outbound reverse federation on an edge.
    pub reverse: Option<ReverseEdgeConfig>,
}

fn poll_secs() -> u64 {
    30
}
fn stale_secs() -> u64 {
    300
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    pub id: String,
    pub url: Option<String>,
    /// Inbound reverse federation on the importing node, in place of `url`.
    pub reverse: Option<ReversePeerConfig>,
    #[serde(default)]
    pub import: bool,
    pub import_model_prefix: Option<String>,
    /// Prefix to prepend to imported public IDs, independent of the remote filter.
    pub import_model_alias_prefix: Option<String>,
    pub dial_token_env: Option<String>,
    #[serde(default)]
    pub share: bool,
    #[serde(default)]
    pub share_models: ShareModels,
    /// Explicit subset of shared chat models also available for stateless native Responses.
    #[serde(default)]
    pub share_responses_models: Vec<String>,
    #[serde(default)]
    pub share_providers: Vec<String>,
    pub accept_token_env: Option<String>,
    /// Dedicated local access or Portal principal used for this peer's calls.
    pub service_key_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Hash, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReversePeerConfig {
    pub token_env: String,
    #[serde(default = "data_connections")]
    pub data_connections: usize,
    #[serde(default = "streams_per_connection")]
    pub streams_per_connection: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReverseEdgeConfig {
    pub center_url: String,
    pub token_env: String,
    /// Explicit outbound proxy for all reverse federation connections.
    pub proxy_url: Option<String>,
    pub proxy_username: Option<String>,
    pub proxy_password_env: Option<String>,
    #[serde(default = "data_connections")]
    pub data_connections: usize,
}

fn data_connections() -> usize {
    2
}
fn streams_per_connection() -> usize {
    16
}

impl ReverseEdgeConfig {
    pub(crate) fn url(&self) -> Result<reqwest::Url> {
        let url = reqwest::Url::parse(&self.center_url)
            .map_err(|_| invalid("invalid reverse federation center_url"))?;
        let loopback = url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.to_canonical().is_loopback())
        });
        if !(url.scheme() == "wss" || url.scheme() == "ws" && loopback)
            || url.host_str().is_none()
            || url.path() != TUNNEL
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid(
                "reverse federation center_url must use WSS and the tunnel path (loopback WS is allowed)",
            ));
        }
        Ok(url)
    }

    pub(crate) fn proxy(&self) -> Result<Option<reqwest::Url>> {
        let credentials_valid = match (&self.proxy_username, &self.proxy_password_env) {
            (None, None) => true,
            (Some(username), Some(reference)) => {
                self.proxy_url.is_some()
                    && !username.is_empty()
                    && username.len() <= 255
                    && !username.chars().any(char::is_control)
                    && !reference.is_empty()
            }
            _ => false,
        };
        if !credentials_valid {
            return Err(invalid(
                "reverse federation proxy_username and proxy_password_env must be set together with proxy_url",
            ));
        }
        let Some(raw) = self.proxy_url.as_deref() else {
            return Ok(None);
        };
        let bad_url = || {
            invalid(
                "reverse federation proxy_url must be an HTTP or SOCKS5 proxy address without credentials, path, query or fragment",
            )
        };
        let url = reqwest::Url::parse(raw).map_err(|_| bad_url())?;
        if !matches!(url.scheme(), "http" | "socks5" | "socks5h")
            || url.host_str().is_none()
            || url.port() == Some(0)
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(bad_url());
        }
        if url.scheme() == "http"
            && self
                .proxy_username
                .as_ref()
                .is_some_and(|u| u.contains(':'))
        {
            return Err(invalid(
                "reverse federation HTTP proxy username cannot contain ':'",
            ));
        }
        Ok(Some(url))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ShareModels {
    Mode(ShareMode),
    Models(Vec<String>),
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareMode {
    All,
}
impl Default for ShareModels {
    fn default() -> Self {
        Self::Models(Vec::new())
    }
}

impl PeerConfig {
    pub(crate) fn origin(&self) -> Result<reqwest::Url> {
        let url = self
            .url
            .as_deref()
            .and_then(|url| reqwest::Url::parse(url).ok())
            .ok_or_else(|| invalid("an importing peer requires a URL"))?;
        let loopback = url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.to_canonical().is_loopback())
                || host == "localhost"
        });
        if url.host_str().is_none()
            || !(url.scheme() == "https" || loopback && url.scheme() == "http")
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid(
                "peer URL must be an HTTPS origin (loopback HTTP is allowed)",
            ));
        }
        Ok(url)
    }
}

impl FederationConfig {
    pub(crate) fn imports(&self) -> bool {
        self.peers.iter().any(|p| p.import)
    }

    pub(crate) fn secret_refs(&self) -> impl Iterator<Item = &String> {
        self.peers
            .iter()
            .flat_map(|p| {
                [
                    p.dial_token_env.as_ref().filter(|_| p.import),
                    p.accept_token_env.as_ref().filter(|_| p.share),
                    p.service_key_env.as_ref().filter(|_| p.share),
                ]
                .into_iter()
                .flatten()
                .chain(p.reverse.iter().map(|r| &r.token_env))
            })
            .chain(
                self.reverse
                    .iter()
                    .flat_map(|r| std::iter::once(&r.token_env).chain(r.proxy_password_env.iter())),
            )
    }

    pub(crate) fn validate(&self, config: &super::Config) -> Result<()> {
        if !valid_code(&self.node_id)
            || self.peers.len() > 64
            || !(1..=3600).contains(&self.catalog_poll_secs)
            || !(self.catalog_poll_secs..=86400).contains(&self.catalog_max_stale_secs)
            || self.deployment_providers.len() > MAX_MODELS
            || self
                .deployment_providers
                .iter()
                .any(|(id, code)| !valid_code(id) || !valid_code(code))
            || self
                .fixed_route_provider
                .as_deref()
                .is_some_and(|code| !valid_code(code))
        {
            return Err(invalid(
                "invalid federation node identity, provider mapping or catalog limits",
            ));
        }
        if config
            .routes
            .iter()
            .any(|r| r.path == CHAT && r.client_protocol != "openai")
        {
            return Err(invalid(
                "federation requires OpenAI Chat Completions at /v1/chat/completions",
            ));
        }
        if let Some(reverse) = &self.reverse {
            reverse.url()?;
            reverse.proxy()?;
            if !(1..=8).contains(&reverse.data_connections) || !self.peers.iter().any(|p| p.share) {
                return Err(invalid(
                    "reverse federation edge requires 1–8 data connections and a sharing peer",
                ));
            }
            require_ref(
                Some(&reverse.token_env),
                "reverse federation edge requires token_env",
            )?;
        }
        let mut ids = HashSet::new();
        let mut prefixes: Vec<&str> = Vec::new();
        for peer in &self.peers {
            if !valid_code(&peer.id) || peer.id == self.node_id || !ids.insert(&peer.id) {
                return Err(invalid(
                    "invalid, duplicate or local federation peer identity",
                ));
            }
            let models = match &peer.share_models {
                ShareModels::Mode(ShareMode::All) => &[][..],
                ShareModels::Models(models) => models,
            };
            if models.len() > MAX_MODELS
                || models.iter().any(|model| !valid_model(model))
                || models.iter().collect::<HashSet<_>>().len() != models.len()
                || peer.share_providers.len() > MAX_MODELS
                || peer
                    .share_providers
                    .iter()
                    .any(|provider| !valid_code(provider))
                || peer.share_providers.iter().collect::<HashSet<_>>().len()
                    != peer.share_providers.len()
            {
                return Err(invalid(
                    "invalid or duplicate federation model/provider selector",
                ));
            }
            if let Some(reverse) = &peer.reverse {
                if !peer.import
                    || peer.url.is_some()
                    || !(1..=8).contains(&reverse.data_connections)
                    || !(1..=64).contains(&reverse.streams_per_connection)
                {
                    return Err(invalid(
                        "reverse federation peer requires import, no URL, 1–8 data connections and 1–64 streams per connection",
                    ));
                }
                require_ref(
                    Some(&reverse.token_env),
                    "reverse federation peer requires token_env",
                )?;
            }
            if peer.import {
                if peer.reverse.is_none() {
                    peer.origin()?;
                }
                if peer
                    .import_model_prefix
                    .as_deref()
                    .is_some_and(|p| p.len() > 128 || !valid_model(p))
                {
                    return Err(invalid("invalid federation import_model_prefix"));
                }
                let prefix = peer
                    .import_model_alias_prefix
                    .as_deref()
                    .or(peer.import_model_prefix.as_deref())
                    .filter(|prefix| prefix.len() <= 128 && valid_model(prefix))
                    .ok_or_else(|| invalid("an importing peer requires an import_model_prefix or import_model_alias_prefix"))?;
                if prefixes
                    .iter()
                    .any(|p| p.starts_with(prefix) || prefix.starts_with(p))
                {
                    return Err(invalid("federation import prefixes must not overlap"));
                }
                prefixes.push(prefix);
                require_ref(
                    peer.dial_token_env.as_deref(),
                    "an importing peer requires dial_token_env",
                )?;
            }
            if !peer.share_responses_models.is_empty()
                && (!peer.share
                    || peer.share_responses_models.len() > MAX_MODELS
                    || peer
                        .share_responses_models
                        .iter()
                        .any(|model| !valid_model(model))
                    || peer
                        .share_responses_models
                        .iter()
                        .collect::<HashSet<_>>()
                        .len()
                        != peer.share_responses_models.len())
            {
                return Err(invalid("invalid federation Responses model selector"));
            }
            if peer.share {
                require_ref(
                    peer.accept_token_env.as_deref(),
                    "a sharing peer requires accept_token_env",
                )?;
                if config.access.is_some() || config.portal.is_some() {
                    require_ref(
                        peer.service_key_env.as_deref(),
                        "a sharing peer requires service_key_env with access or Portal",
                    )?;
                }
            }
            if peer.service_key_env.as_ref().is_some_and(String::is_empty) {
                return Err(invalid("empty federation service_key_env"));
            }
        }
        Ok(())
    }
}

pub(crate) fn valid_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 128
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub(crate) fn valid_model(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id != "*"
        && id.chars().all(|c| !c.is_control() && !c.is_whitespace())
}

fn require_ref(value: Option<&str>, message: &str) -> Result<()> {
    if value.is_none_or(str::is_empty) {
        return Err(invalid(message));
    }
    Ok(())
}

fn invalid(message: &str) -> Error {
    Error::Config(message.into())
}
