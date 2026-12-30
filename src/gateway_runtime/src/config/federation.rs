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

/// File extension carried alongside the registry so existing PeerConfig
/// struct literals keep compiling. Plain Config parsing rejects this extension.
#[derive(Clone, Default)]
pub(crate) struct ImportPolicy {
    private: HashSet<String>,
    pub(crate) ws_connections: HashMap<String, usize>,
    pub(crate) ws_exports: HashMap<String, String>,
    pub(crate) tls: Option<(std::net::SocketAddr, std::sync::Arc<rustls::ServerConfig>)>,
}

impl ImportPolicy {
    pub(crate) fn extract(file: &mut toml::Value) -> Result<Self> {
        let mut policy = Self::default();
        for peer in file
            .get_mut("federation")
            .and_then(|f| f.get_mut("peers"))
            .and_then(toml::Value::as_array_mut)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table_mut)
        {
            if let Some(value) = peer
                .get_mut("reverse")
                .and_then(toml::Value::as_table_mut)
                .and_then(|reverse| reverse.remove("websocket_connections"))
            {
                let id = peer
                    .get("id")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| invalid("missing peer id"))?;
                let count = value
                    .as_integer()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| invalid("invalid websocket_connections"))?;
                policy.ws_connections.insert(id.into(), count);
            }
            if let Some(model) = peer.remove("share_responses_ws_model") {
                let id = peer
                    .get("id")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| invalid("missing peer id"))?;
                let model = model
                    .as_str()
                    .filter(|s| valid_model(s))
                    .ok_or_else(|| invalid("invalid share_responses_ws_model"))?;
                policy.ws_exports.insert(id.into(), model.into());
            }
            if let Some(flag) = peer.remove("expose_imports") {
                if peer.get("import").and_then(toml::Value::as_bool) != Some(true) {
                    return Err(invalid("expose_imports requires import"));
                }
                if !flag
                    .as_bool()
                    .ok_or_else(|| invalid("expose_imports must be boolean"))?
                {
                    let id = peer
                        .get("id")
                        .and_then(toml::Value::as_str)
                        .ok_or_else(|| invalid("missing peer id"))?;
                    policy.private.insert(id.into());
                }
            }
        }
        Ok(policy)
    }

    pub(crate) fn exposed(&self, id: &str) -> bool {
        !self.private.contains(id)
    }

    pub(crate) fn validate(&self, config: &super::Config) -> Result<()> {
        if self.tls.is_some()
            && !config
                .federation
                .as_ref()
                .is_some_and(|f| f.peers.iter().any(|p| p.reverse.is_some()))
        {
            return Err(invalid("federation.tls requires an importing reverse peer"));
        }
        for (id, count) in &self.ws_connections {
            let reverse = config
                .federation
                .as_ref()
                .ok_or_else(|| invalid("missing federation"))?
                .provider(id)?
                .reverse
                .as_ref()
                .ok_or_else(|| invalid("missing reverse peer"))?;
            if *count >= reverse.data_connections {
                return Err(invalid(
                    "websocket_connections must leave at least one general data connection",
                ));
            }
        }
        for (id, model) in &self.ws_exports {
            let sharing = config.federation.as_ref().is_some_and(|f| {
                f.reverse.is_some() && f.peers.iter().any(|p| p.id == *id && p.share)
            });
            if !sharing
                || !config.routes.iter().any(|r| {
                    r.path == RESPONSES
                        && r.client_protocol == "openai-responses-ws"
                        && r.upstream_protocol == "openai-responses-ws"
                        && !r.byok
                        && !r.portal_models
                        && !r.upstream_url.starts_with("peer:")
                        && r.upstream_model.as_ref() == Some(model)
                })
            {
                return Err(invalid(
                    "share_responses_ws_model requires reverse sharing and a matching local native /v1/responses WebSocket route",
                ));
            }
        }
        for id in &self.private {
            let peer = config
                .federation
                .as_ref()
                .ok_or_else(|| invalid("missing federation"))?
                .provider(id)?;
            if let Some(prefix) = peer.prefix()
                && config
                    .routing
                    .models
                    .iter()
                    .any(|m| m.path == CHAT && m.model.starts_with(prefix))
            {
                return Err(invalid("private peer prefix conflicts with explicit model"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationConfig {
    /// Optional host-only second factor for peer inference, never loaded from a peer or JSON.
    #[serde(skip)]
    pub chat_authorizer: Option<std::sync::Arc<dyn FederationChatAuthorizer>>,
    /// Host-only sealed ingress. Never negotiated with a peer.
    #[serde(skip)]
    pub chat_opener: Option<std::sync::Arc<dyn FederationChatOpener>>,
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

/// The host must authenticate the caller, open the envelope, apply policy and
/// reject replays before releasing a unique, request-bound response key.
/// The key must never be reused, including across sessions or retry attempts.
pub struct OpenedChat {
    pub json: Vec<u8>,
    pub response_key: [u8; 32],
}

pub trait FederationChatOpener: std::fmt::Debug + Send + Sync {
    fn open<'a>(
        &'a self,
        proof: &'a str,
        envelope: &'a [u8],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<OpenedChat>> + Send + 'a>>;
}

/// Independent authorization after peer authentication and bounded body collection.
/// A configured host accepts only plain JSON chat POSTs with a single proof header.
/// Implementations must bind the proof to the exact bytes and enforce freshness.
pub trait FederationChatAuthorizer: std::fmt::Debug + Send + Sync {
    fn authorize<'a>(
        &'a self,
        proof: &'a str,
        body: &'a [u8],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>;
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
        let transport = match url.scheme() {
            "tls" => {
                matches!(url.path(), "" | "/")
                    && url.port().is_some_and(|p| p != 0)
                    && url.host_str().is_some_and(|h| {
                        rustls::pki_types::ServerName::try_from(h.trim_matches(['[', ']'])).is_ok()
                    })
            }
            "ws" | "wss" => (url.scheme() == "wss" || loopback) && url.path() == TUNNEL,
            _ => false,
        };
        if !transport
            || url.host_str().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid(
                "reverse federation center_url requires tls://host:port or WSS and the tunnel path (loopback WS is allowed)",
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

/// Resolve one raw model using the same rules at config time and refresh.
/// Without an alias the caller can reuse the existing model ID.
pub(crate) fn import_name<'a>(
    model: &'a str,
    filter: Option<&str>,
    alias_prefix: Option<&str>,
) -> Option<std::borrow::Cow<'a, str>> {
    if !valid_model(model) || filter.is_some_and(|prefix| !model.starts_with(prefix)) {
        return None;
    }
    match alias_prefix {
        None => Some(model.into()),
        Some(prefix) => {
            let name = format!("{prefix}{model}");
            valid_model(&name).then(|| name.into())
        }
    }
}

impl PeerConfig {
    pub(crate) fn imported_name(&self, model: &str) -> Option<String> {
        if !self.import {
            return None;
        }
        import_name(
            model,
            self.import_model_prefix.as_deref(),
            self.import_model_alias_prefix.as_deref(),
        )
        .map(std::borrow::Cow::into_owned)
    }

    pub(crate) fn prefix(&self) -> Option<&str> {
        self.import_model_alias_prefix
            .as_deref()
            .or(self.import_model_prefix.as_deref())
    }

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
    pub(crate) fn provider(&self, id: &str) -> Result<&PeerConfig> {
        self.peers
            .iter()
            .find(|p| p.import && p.id == id)
            .ok_or_else(|| invalid("unknown or non-importing peer provider"))
    }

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
            if models.iter().any(|model| !valid_model(model))
                || models.iter().collect::<HashSet<_>>().len() != models.len()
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
                    || !(1..=tokio::sync::Semaphore::MAX_PERMITS)
                        .contains(&reverse.streams_per_connection)
                {
                    return Err(invalid(
                        "reverse federation peer requires import, no URL, 1–8 data connections and a positive stream count supported by the runtime",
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

pub(crate) const NATIVE_ALPN: &[u8] = b"restai-federation-h2-v1";

/// The standalone loader owns listeners. Embedded config must not silently
/// accept a listener it will never bind. Load and verify keys before publication.
impl ImportPolicy {
    pub(crate) fn load_tls(
        &mut self,
        file: &mut toml::Value,
        path: &std::path::Path,
    ) -> Result<()> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        use std::sync::Arc;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Listener {
            listen: std::net::SocketAddr,
            cert_file: std::path::PathBuf,
            key_file: std::path::PathBuf,
        }
        let Some(value) = file
            .get_mut("federation")
            .and_then(toml::Value::as_table_mut)
            .and_then(|f| f.remove("tls"))
        else {
            return Ok(());
        };
        let listener: Listener = value
            .try_into()
            .map_err(|e: toml::de::Error| Error::Config(e.to_string()))?;
        if listener.listen.port() == 0 {
            return Err(invalid("federation.tls.listen requires a fixed port"));
        }
        let base = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        let certs = CertificateDer::pem_file_iter(base.join(listener.cert_file))
            .map_err(|_| invalid("cannot read federation TLS certificate"))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| invalid("invalid federation TLS certificate"))?;
        let key = PrivateKeyDer::from_pem_file(base.join(listener.key_file))
            .map_err(|_| invalid("cannot read federation TLS private key"))?;
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(Error::http)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|_| invalid("invalid federation TLS certificate or key pair"))?;
        tls.alpn_protocols = vec![NATIVE_ALPN.to_vec()];
        self.tls = Some((listener.listen, Arc::new(tls)));
        Ok(())
    }
}
