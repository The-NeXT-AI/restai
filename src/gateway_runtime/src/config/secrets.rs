//! Snapshot credentials without mutating the process environment.
use crate::{Error, Result};
use futures_util::future::BoxFuture;
use std::{collections::HashMap, fmt};

pub trait SecretProvider: Send + Sync {
    fn resolve<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, Result<String>>;
}
#[derive(Debug, Default)]
pub struct EnvSecrets;
impl SecretProvider for EnvSecrets {
    fn resolve<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            std::env::var(reference)
                .map_err(|_| Error::Config(format!("missing credential reference {reference}")))
        })
    }
}
#[derive(Clone, Default)]
pub struct MapSecrets(pub HashMap<String, String>);
impl fmt::Debug for MapSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MapSecrets")
            .field("entries", &self.0.len())
            .finish()
    }
}
impl SecretProvider for MapSecrets {
    fn resolve<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            self.0
                .get(reference)
                .cloned()
                .ok_or_else(|| Error::Config(format!("missing credential reference {reference}")))
        })
    }
}
pub(crate) struct ResolvedSecrets(HashMap<String, String>);
impl ResolvedSecrets {
    #[cfg(feature = "otel")]
    pub(crate) fn from_entries(entries: Vec<(String, String)>) -> Self {
        Self(entries.into_iter().collect())
    }
    pub(crate) fn environment_registry(
        &mut self,
        registry: &crate::plugin::Registry,
    ) -> Result<()> {
        if let Some(tools) = registry.server_tools() {
            for reference in tools.secret_refs() {
                if !self.0.contains_key(reference) {
                    self.0
                        .insert(reference.into(), crate::config::secret(reference)?);
                }
            }
        }
        Ok(())
    }
    pub(crate) async fn load_registry(
        &mut self,
        registry: &crate::plugin::Registry,
        provider: &dyn SecretProvider,
    ) -> Result<()> {
        if let Some(tools) = registry.server_tools() {
            for reference in tools.secret_refs() {
                if self.0.contains_key(reference) {
                    continue;
                }
                let value = provider.resolve(reference).await.map_err(|_| {
                    Error::Config(format!(
                        "cannot resolve MCP credential reference {reference}"
                    ))
                })?;
                if value.is_empty() || http::HeaderValue::from_str(&value).is_err() {
                    return Err(Error::Config(format!(
                        "invalid MCP credential reference {reference}"
                    )));
                }
                self.0.insert(reference.into(), value);
            }
        }
        Ok(())
    }

    /// Catalog-borne credentials resolve from the config, never the process
    /// environment; they shadow same-named environment variables.
    fn insert_portal_secrets(
        values: &mut HashMap<String, String>,
        config: &crate::config::Config,
    ) -> Result<()> {
        for (reference, value) in &config.portal_secrets.0 {
            if value.is_empty() || http::HeaderValue::from_str(value).is_err() {
                return Err(Error::Config(format!(
                    "invalid portal credential {reference}"
                )));
            }
            values.insert(reference.clone(), value.clone());
        }
        Ok(())
    }

    pub(crate) fn environment(config: &crate::config::Config) -> Result<Self> {
        let mut values = HashMap::new();
        Self::insert_portal_secrets(&mut values, config)?;
        for reference in config.gateway_api_key_env.iter().chain(
            config
                .routes
                .iter()
                .filter_map(|route| route.api_key_env.as_ref()),
        ) {
            if !values.contains_key(reference) {
                values.insert(reference.clone(), crate::config::secret(reference)?);
            }
        }
        for reference in config
            .routing
            .deployments
            .iter()
            .filter_map(|d| d.api_key_env.as_ref())
            .chain(config.observability.metrics_key_env.iter())
            .chain(config.billing_backend.as_ref().and_then(|b| b.secret()))
            .chain(
                config
                    .live_webrtc
                    .iter()
                    .flat_map(|live| live.secret_refs()),
            )
            .chain(config.federation.iter().flat_map(|f| f.secret_refs()))
            .chain(
                config
                    .observability
                    .otel
                    .headers
                    .values()
                    .filter(|_| config.observability.otel.enabled),
            )
            .chain(config.upstream_key_env.values())
        {
            if !values.contains_key(reference) {
                values.insert(reference.clone(), crate::config::secret(reference)?);
            }
        }
        if let Some(portal) = &config.portal {
            values.insert(
                portal.service_token_env.clone(),
                crate::config::secret(&portal.service_token_env)?,
            );
        }
        if let Some(access) = &config.access {
            for reference in access.secret_refs() {
                if !values.contains_key(reference) {
                    values.insert(reference.into(), crate::config::secret(reference)?);
                }
            }
        }
        if let Some(storage) = &config.media_storage {
            for reference in storage.secret_refs() {
                if !values.contains_key(reference) {
                    values.insert(reference.into(), crate::config::secret(reference)?);
                }
            }
        }
        Ok(Self(values))
    }

    pub(crate) async fn load(
        config: &crate::config::Config,
        provider: &dyn SecretProvider,
    ) -> Result<Self> {
        let mut values = HashMap::new();
        Self::insert_portal_secrets(&mut values, config)?;
        for reference in config
            .gateway_api_key_env
            .iter()
            .chain(config.routes.iter().filter_map(|r| r.api_key_env.as_ref()))
            .chain(
                config
                    .routing
                    .deployments
                    .iter()
                    .filter_map(|d| d.api_key_env.as_ref()),
            )
            .chain(config.observability.metrics_key_env.iter())
            .chain(config.billing_backend.as_ref().and_then(|b| b.secret()))
            .chain(
                config
                    .live_webrtc
                    .iter()
                    .flat_map(|live| live.secret_refs()),
            )
            .chain(config.federation.iter().flat_map(|f| f.secret_refs()))
            .chain(
                config
                    .observability
                    .otel
                    .headers
                    .values()
                    .filter(|_| config.observability.otel.enabled),
            )
            .chain(config.upstream_key_env.values())
        {
            if values.contains_key(reference) {
                continue;
            }
            // Provider errors may contain credentials; never propagate their text.
            let value = provider.resolve(reference).await.map_err(|_| {
                Error::Config(format!("cannot resolve credential reference {reference}"))
            })?;
            if value.is_empty() || http::HeaderValue::from_str(&value).is_err() {
                return Err(Error::Config(format!(
                    "invalid credential reference {reference}"
                )));
            }
            values.insert(reference.clone(), value);
        }
        if let Some(portal) = &config.portal {
            let value = provider
                .resolve(&portal.service_token_env)
                .await
                .map_err(|_| Error::Config("cannot resolve portal service credential".into()))?;
            values.insert(portal.service_token_env.clone(), value);
        }
        if let Some(access) = &config.access {
            for reference in access.secret_refs() {
                if !values.contains_key(reference) {
                    let value = provider.resolve(reference).await.map_err(|_| {
                        Error::Config(format!("cannot resolve credential reference {reference}"))
                    })?;
                    if value.is_empty() {
                        return Err(Error::Config(format!(
                            "invalid credential reference {reference}"
                        )));
                    }
                    values.insert(reference.into(), value);
                }
            }
        }
        if let Some(storage) = &config.media_storage {
            for reference in storage.secret_refs() {
                if !values.contains_key(reference) {
                    let value = provider.resolve(reference).await.map_err(|_| {
                        Error::Config(format!("cannot resolve credential reference {reference}"))
                    })?;
                    if value.is_empty() || http::HeaderValue::from_str(&value).is_err() {
                        return Err(Error::Config(format!(
                            "invalid credential reference {reference}"
                        )));
                    }
                    values.insert(reference.into(), value);
                }
            }
        }
        Ok(Self(values))
    }
    pub(crate) fn get(&self, reference: &str) -> Result<String> {
        self.0
            .get(reference)
            .cloned()
            .ok_or_else(|| Error::Config(format!("unresolved credential reference {reference}")))
    }
}
