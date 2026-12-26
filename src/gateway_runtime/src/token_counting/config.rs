use crate::{Error, Result};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TokenCountingConfig {
    pub tokenizers: Vec<TokenizerConfig>,
    /// Deployment guarantees for simple, fully rendered chat requests only.
    pub verified_input_margin: HashMap<String, u64>,
    pub verified_byte_overhead: HashMap<String, u64>,
    /// Explicit provider endpoints, keyed by deployment metering identity.
    pub upstream_urls: HashMap<String, String>,
    pub max_file_bytes: usize,
    pub max_total_file_bytes: usize,
    pub max_render_bytes: usize,
}
impl Default for TokenCountingConfig {
    fn default() -> Self {
        Self {
            tokenizers: vec![],
            verified_input_margin: HashMap::new(),
            verified_byte_overhead: HashMap::new(),
            upstream_urls: HashMap::new(),
            max_file_bytes: 128 * 1024 * 1024,
            max_total_file_bytes: 512 * 1024 * 1024,
            max_render_bytes: 8 * 1024 * 1024,
        }
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenizerConfig {
    pub id: String,
    /// Hugging Face tokenizer.json, loaded locally; never downloads model code.
    pub path: PathBuf,
    /// Defaults to a sibling tokenizer_config.json when it exists.
    pub tokenizer_config: Option<PathBuf>,
    /// Optional template file override; otherwise use tokenizer_config.json.
    pub chat_template: Option<PathBuf>,
    pub models: Vec<String>,
    #[serde(default = "yes")]
    pub add_generation_prompt: bool,
    #[serde(default)]
    pub template_kwargs: BTreeMap<String, Value>,
}
fn yes() -> bool {
    true
}
impl TokenCountingConfig {
    pub(crate) fn resolve_paths(&mut self, base: &Path) {
        for tokenizer in &mut self.tokenizers {
            for path in std::iter::once(&mut tokenizer.path)
                .chain(tokenizer.tokenizer_config.iter_mut())
                .chain(tokenizer.chat_template.iter_mut())
            {
                if path.is_relative() {
                    *path = base.join(&*path);
                }
            }
        }
    }
    pub(crate) fn validate_origins(
        &self,
        config: &crate::config::Config,
        registry: &crate::plugin::Registry,
    ) -> Result<()> {
        if self.upstream_urls.is_empty() {
            return Ok(());
        }
        let check = |protocol: &str,
                     upstream: &str,
                     model: Option<&str>,
                     metering: Option<&str>|
         -> Result<()> {
            let upstream = reqwest::Url::parse(upstream).expect("validated inference URL");
            let metadata = if model.is_none() {
                registry
                    .adapter(protocol)?
                    .path_metadata(upstream.path())
                    .ok()
                    .flatten()
            } else {
                None
            };
            let identity = metering
                .or(model)
                .or_else(|| metadata.as_ref().map(|m| m.model.as_str()));
            if let Some(url) = identity.and_then(|m| self.upstream_urls.get(m))
                && reqwest::Url::parse(url)
                    .expect("validated count URL")
                    .origin()
                    != upstream.origin()
            {
                return Err(Error::Config(
                    "count endpoint must use the inference origin".into(),
                ));
            }
            Ok(())
        };
        for route in &config.routes {
            check(
                &route.upstream_protocol,
                &route.upstream_url,
                route.upstream_model.as_deref(),
                None,
            )?;
        }
        for deployment in &config.routing.deployments {
            check(
                &deployment.protocol,
                &deployment.url,
                deployment.model.as_deref(),
                deployment.metering_model.as_deref(),
            )?;
        }
        Ok(())
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if self.tokenizers.len() > 64
            || self.upstream_urls.len() > 4096
            || !(1024..=512 * 1024 * 1024).contains(&self.max_file_bytes)
            || !(self.max_file_bytes..=2 * 1024 * 1024 * 1024).contains(&self.max_total_file_bytes)
            || !(1024..=64 * 1024 * 1024).contains(&self.max_render_bytes)
        {
            return Err(Error::Config("invalid token-counting capacities".into()));
        }
        let mut ids = HashSet::new();
        let mut models = HashSet::new();
        for tokenizer in &self.tokenizers {
            if tokenizer.id.is_empty()
                || tokenizer.id.len() > 128
                || !ids.insert(&tokenizer.id)
                || tokenizer.path.as_os_str().is_empty()
                || tokenizer.models.is_empty()
                || tokenizer.models.len() > 65536
                || tokenizer
                    .models
                    .iter()
                    .any(|m| m.is_empty() || m.len() > 256 || !models.insert(m))
                || tokenizer
                    .template_kwargs
                    .keys()
                    .any(|k| ["messages", "tools", "add_generation_prompt"].contains(&k.as_str()))
            {
                return Err(Error::Config(
                    "invalid/duplicate tokenizer or model binding".into(),
                ));
            }
        }
        if self
            .verified_input_margin
            .keys()
            .any(|k| !models.contains(k) || self.verified_byte_overhead.contains_key(k))
            || self
                .verified_input_margin
                .iter()
                .chain(&self.verified_byte_overhead)
                .any(|(k, v)| k.is_empty() || k.len() > 256 || *v > 100_000_000)
        {
            return Err(Error::Config(
                "invalid or ambiguous verified token-counting contract".into(),
            ));
        }
        for (model, url) in &self.upstream_urls {
            let url = reqwest::Url::parse(url)
                .map_err(|_| Error::Config("invalid count-token upstream URL".into()))?;
            if model.is_empty()
                || model.len() > 256
                || !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(Error::Config("invalid count-token endpoint binding".into()));
            }
        }
        if !cfg!(feature = "local-tokenizers") && !self.tokenizers.is_empty() {
            return Err(Error::Config(
                "local tokenizers require the local-tokenizers feature".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tokenizers_and_limits_fail_closed_before_loading_or_network_access() {
        let valid: TokenizerConfig = serde_json::from_value(
            serde_json::json!({"id":"local","path":"tokenizer.json","models":["p/m"]}),
        )
        .unwrap();
        for case in [
            "duplicate-id",
            "unconfigured-tokenizer",
            "conflicting-input-bounds",
            "duplicate-model",
            "empty-model",
            "reserved-context",
            "file-limit",
            "render-limit",
            "invalid-url",
        ] {
            let mut c = TokenCountingConfig {
                tokenizers: vec![valid.clone()],
                ..Default::default()
            };
            match case {
                "duplicate-id" | "duplicate-model" => {
                    let mut other = valid.clone();
                    if case == "duplicate-model" {
                        other.id = "other".into();
                    } else {
                        other.models = vec!["other".into()];
                    }
                    c.tokenizers.push(other);
                }
                "unconfigured-tokenizer" => {
                    c.verified_input_margin.insert("other".into(), 10);
                }
                "conflicting-input-bounds" => {
                    c.verified_input_margin.insert("p/m".into(), 10);
                    c.verified_byte_overhead.insert("p/m".into(), 1);
                }
                "empty-model" => c.tokenizers[0].models = vec!["".into()],
                "reserved-context" => {
                    c.tokenizers[0]
                        .template_kwargs
                        .insert("messages".into(), Value::Null);
                }
                "file-limit" => c.max_file_bytes = 0,
                "render-limit" => c.max_render_bytes = 0,
                "invalid-url" => {
                    c.upstream_urls
                        .insert("p/m".into(), "https://secret@private.example/count".into());
                }
                _ => unreachable!(),
            }
            assert!(c.validate().is_err(), "{case}");
        }
        let mut c = TokenCountingConfig {
            tokenizers: vec![valid],
            ..Default::default()
        };
        c.resolve_paths(Path::new("/trusted/config"));
        assert_eq!(
            c.tokenizers[0].path,
            Path::new("/trusted/config/tokenizer.json")
        );
    }
}
