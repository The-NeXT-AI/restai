//! Explicit HTTP-to-WS and native task-oriented speech WS routes.
use super::*;
use serde::Deserialize;
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeechBridgeConfig {
    pub max_audio_seconds: u64,
    pub max_text_bytes: usize,
    pub max_messages: u64,
    pub max_session_bytes: u64,
}
impl Default for SpeechBridgeConfig {
    fn default() -> Self {
        Self {
            max_audio_seconds: 300,
            max_text_bytes: 16000,
            max_messages: 10000,
            max_session_bytes: 64 * 1024 * 1024,
        }
    }
}
impl SpeechBridgeConfig {
    pub(super) fn validate(&self, c: &Config, registry: &Registry) -> Result<()> {
        if !(1..=3600).contains(&self.max_audio_seconds)
            || !(1..=80000).contains(&self.max_text_bytes)
            || !(1..=1_000_000).contains(&self.max_messages)
            || self.max_session_bytes == 0
        {
            return Err(Error::Config("invalid speech_bridge capacity".into()));
        }
        for r in &c.routes {
            if r.portal_models && super::catalog_protocols::is_pending(&r.upstream_url) {
                continue;
            }
            let upstream = registry.adapter(&r.upstream_protocol)?;
            let Some(target) = upstream
                .operation()
                .filter(|s| s.speech_websocket().is_some())
            else {
                continue;
            };
            let client = registry.adapter(&r.client_protocol)?;
            let source = client.operation().ok_or_else(|| {
                Error::Config("speech bridge requires an HTTP speech operation".into())
            })?;
            let native = source.speech_websocket().is_some() && source.name == target.name;
            if (!native && !source.can_bridge_speech(target))
                || client.websocket_protocol().is_some()
            {
                return Err(Error::Config("unsupported speech/WS backend pair".into()));
            }
            if c.access
                .as_ref()
                .is_some_and(|a| a.tenants.iter().any(|t| t.tokens_per_minute.is_some()))
                && !c
                    .speech_model(&r.path)
                    .is_some_and(|(_, p)| p.token_priced())
            {
                return Err(Error::Config(
                    "speech bridge uses seconds/characters and cannot enforce token TPM".into(),
                ));
            }
            if c.access.as_ref().is_some_and(|a| a.accounting.is_some())
                && c.speech_model(&r.path).is_none()
            {
                return Err(Error::Config(
                    "funded speech route requires access.accounting.speech_models pricing".into(),
                ));
            }
            if r.upstream_model.is_none()
                || r.stream.is_some()
                || !r.filters.is_empty()
                || (!r.portal_models && c.routing.models.iter().any(|m| m.path == r.path))
                || c.media_storage
                    .as_ref()
                    .is_some_and(|m| m.audio_routes.contains(&r.path))
                || c.upstream_ca_file.is_some()
                || c.websocket.responses_paths.contains(&r.path)
            {
                return Err(Error::Config("speech bridge requires fixed model; no filters, stream override, fallback, BYOK, Portal, S3 or custom CA".into()));
            }
            let u = reqwest::Url::parse(&r.upstream_url)
                .map_err(|_| Error::Config("invalid speech WS URL".into()))?;
            let loopback = u.host_str().is_some_and(|h| {
                h == "localhost"
                    || h.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|a| a.to_canonical().is_loopback())
            });
            if !(u.scheme() == "wss" || u.scheme() == "ws" && loopback)
                || u.host_str().is_none()
                || !u.username().is_empty()
                || u.password().is_some()
                || u.fragment().is_some()
                || u.query().is_some()
            {
                return Err(Error::Config("speech upstream requires fixed wss (ws only on loopback), no query/credentials/fragment".into()));
            }
        }
        Ok(())
    }
}
