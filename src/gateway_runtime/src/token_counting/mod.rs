//! Native, opt-in Hugging Face tokenizers. No model weights or executable model code.
mod config;
use crate::{Error, Result};
pub use config::{TokenCountingConfig, TokenizerConfig};
#[cfg(feature = "local-tokenizers")]
use std::sync::{Mutex, Weak};
use std::{collections::HashMap, sync::Arc};
#[cfg(feature = "local-tokenizers")]
mod local;
#[cfg(feature = "local-tokenizers")]
pub(crate) use local::Loaded;
#[cfg(not(feature = "local-tokenizers"))]
pub(crate) struct Loaded;
#[derive(Default)]
pub(crate) struct StateBank {
    #[cfg(feature = "local-tokenizers")]
    files: Mutex<HashMap<[u8; 32], Weak<Loaded>>>,
}
pub(crate) struct Prepared {
    by_model: HashMap<String, Arc<Loaded>>,
}
impl Prepared {
    pub(crate) fn prepare(config: &TokenCountingConfig, bank: &StateBank) -> Result<Self> {
        config.validate()?;
        #[allow(unused_mut)]
        let mut by_model = HashMap::new();
        #[cfg(feature = "local-tokenizers")]
        {
            let mut total = 0usize;
            for spec in &config.tokenizers {
                let artifacts = local::Artifacts::read(spec, config, &mut total)?;
                let mut cache = bank
                    .files
                    .lock()
                    .map_err(|_| Error::Config("tokenizer cache poisoned".into()))?;
                cache.retain(|_, tokenizer| tokenizer.strong_count() != 0);
                let loaded =
                    if let Some(loaded) = cache.get(&artifacts.hash).and_then(Weak::upgrade) {
                        loaded
                    } else {
                        let loaded = Arc::new(Loaded::load(spec, artifacts)?);
                        cache.insert(loaded.hash, Arc::downgrade(&loaded));
                        loaded
                    };
                for model in &spec.models {
                    by_model.insert(model.clone(), loaded.clone());
                }
            }
        }
        #[cfg(not(feature = "local-tokenizers"))]
        let _ = bank;
        Ok(Self { by_model })
    }
    pub(crate) fn get(&self, model: &str) -> Option<Arc<Loaded>> {
        self.by_model.get(model).cloned()
    }
}
/// Offline CLI validation: bounded parse of tokenizer artifacts and templates.
pub fn validate_files(config: &TokenCountingConfig) -> Result<()> {
    Prepared::prepare(config, &StateBank::default()).map(|_| ())
}
#[cfg(not(feature = "local-tokenizers"))]
impl Loaded {
    pub(crate) fn count(
        &self,
        _: crate::protocol::counting::CountProtocol,
        _: &serde_json::Value,
        _: &str,
        _: usize,
    ) -> Result<u64> {
        Err(Error::Unsupported(
            "local-tokenizers feature is disabled".into(),
        ))
    }
}
