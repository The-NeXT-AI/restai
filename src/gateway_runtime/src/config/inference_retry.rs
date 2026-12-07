use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u8>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct InferenceRetryConfig {
    pub defaults: RetryOverride,
    pub protocols: BTreeMap<String, RetryOverride>,
}

impl InferenceRetryConfig {
    pub(crate) fn retry_limit(&self, protocol: &str, model: Option<RetryOverride>) -> u8 {
        let model = model.unwrap_or_default();
        let protocol = self.protocols.get(protocol).copied().unwrap_or_default();
        let enabled = model
            .enabled
            .or(protocol.enabled)
            .or(self.defaults.enabled)
            .unwrap_or(false);
        if enabled {
            model
                .max_retries
                .or(protocol.max_retries)
                .or(self.defaults.max_retries)
                .unwrap_or(2)
        } else {
            0
        }
    }
}

pub(crate) fn retry_after(value: Option<&http::HeaderValue>) -> Option<std::time::Duration> {
    let value = value?.to_str().ok()?;
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(std::time::Duration::from_secs(seconds));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    Some(
        when.duration_since(std::time::SystemTime::now())
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_inherit_each_field_and_can_reenable_a_protocol_default() {
        let config: InferenceRetryConfig = toml::from_str(
            r#"
            [defaults]
            enabled = true
            max_retries = 3
            [protocols.openai-responses]
            enabled = false
            [protocols.openai]
            max_retries = 1
            "#,
        )
        .unwrap();
        assert_eq!(config.retry_limit("anthropic", None), 3);
        assert_eq!(config.retry_limit("openai", None), 1);
        assert_eq!(config.retry_limit("openai-responses", None), 0);
        assert_eq!(
            config.retry_limit(
                "openai-responses",
                Some(RetryOverride {
                    enabled: Some(true),
                    max_retries: None,
                })
            ),
            3
        );
        assert_eq!(
            config.retry_limit(
                "openai",
                Some(RetryOverride {
                    enabled: None,
                    max_retries: Some(0),
                })
            ),
            0
        );
        assert_eq!(
            InferenceRetryConfig::default().retry_limit("openai", None),
            0
        );
    }
}
