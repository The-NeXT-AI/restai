//! Upstream usage observation, independent of client usage visibility and filters.
//! Values are cumulative snapshots, never an instruction to debit an account.
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
pub(crate) fn count(value: crate::json::Ref<'_>, key: &str) -> Result<Option<u64>> {
    match value.get(key) {
        None => Ok(None),
        Some(v) if v.is_null() => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| crate::Error::Protocol("invalid provider token counter".into())),
    }
}

/// Cache writes attributed to an explicit TTL tier (Anthropic-style 5m/1h).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CacheWriteUse {
    pub ttl_seconds: u64,
    pub tokens: u64,
}

/// Additional provider facts for opt-in rating. Keep the v2 aggregate counters
/// and their serialized representation unchanged, including during SSE merges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderDetails {
    /// Already included in output_tokens, never added a second time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    pub writes: Option<[CacheWriteUse; 2]>,
    pub cache_hit: Option<u64>,
    pub cache_miss: Option<u64>,
    pub served_model: Option<String>,
    pub invalid: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BillingRecord {
    #[serde(skip)]
    pub provider_details: Option<Box<ProviderDetails>>,
    #[serde(skip)]
    pub modality_usage: Option<super::realtime::Usage>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    /// TTL-attributed cache writes for pricebooks with per-TTL write tiers.
    pub cache_write_ttls: Option<Vec<CacheWriteUse>>,
    /// Media metering: final billable units (images/seconds/minutes/hours or
    /// characters) after the gateway's rounding/doubling rules, plus the
    /// pricing tier key (resolution/quality). Mutually exclusive with tokens.
    pub units: Option<u64>,
    pub tier: Option<String>,
    /// Decimal text, not floating-point money. The gateway does not price tokens.
    pub amount: Option<String>,
    pub currency: Option<String>,
    pub metadata: Map<String, Value>,
}
impl BillingRecord {
    pub(crate) fn details(&mut self) -> &mut ProviderDetails {
        self.provider_details.get_or_insert_with(Default::default)
    }

    /// Duplicate billing keys are ambiguous even if a legacy aggregate is usable.
    #[cfg(any(
        feature = "protocol-openai",
        feature = "protocol-anthropic",
        feature = "protocol-gemini"
    ))]
    pub(crate) fn check_keys(&mut self, node: crate::json::Ref<'_>, names: &[&str]) {
        let Some(fields) = node.as_object() else {
            return;
        };
        let mut seen = 0u32;
        for (name, _) in fields.iter() {
            if let Some(i) = names.iter().position(|s| *s == name) {
                let bit = 1u32 << i;
                if seen & bit != 0 {
                    self.details().invalid = true;
                    return;
                }
                seen |= bit;
            }
        }
    }
    /// Only the strict profiles consume this attribution. A malformed optional
    /// breakdown must never change a legacy aggregate or corrupt a later frame.
    #[cfg(any(feature = "protocol-openai", feature = "protocol-anthropic"))]
    pub(crate) fn observe_write_details(
        &mut self,
        node: crate::json::Ref<'_>,
        keys: [(&str, u64); 2],
    ) {
        let details = self.details();
        let Some(fields) = node.as_object() else {
            details.invalid = true;
            return;
        };
        let mut writes = keys.map(|(_, ttl_seconds)| CacheWriteUse {
            ttl_seconds,
            tokens: 0,
        });
        let mut seen = [false; 2];
        for (name, value) in fields.iter() {
            let Some(i) = keys.iter().position(|(k, _)| *k == name) else {
                details.invalid = true;
                return;
            };
            let Some(tokens) = value.as_u64() else {
                details.invalid = true;
                return;
            };
            if seen[i] || details.writes.is_some_and(|old| old[i].tokens > tokens) {
                details.invalid = true;
                return;
            }
            seen[i] = true;
            writes[i].tokens = tokens;
        }
        details.invalid |= !seen.into_iter().all(|b| b);
        details.writes = Some(writes);
    }

    /// Compare only counters present in both cumulative snapshots.
    pub fn regresses(&self, update: &Self) -> bool {
        [
            (self.input_tokens, update.input_tokens),
            (self.output_tokens, update.output_tokens),
            (self.cached_input_tokens, update.cached_input_tokens),
            (
                self.cache_creation_input_tokens,
                update.cache_creation_input_tokens,
            ),
        ]
        .into_iter()
        .any(|(old, new)| old.zip(new).is_some_and(|(a, b)| b < a))
    }
    pub fn cache_write_tokens(&self, ttl_seconds: u64) -> Option<u64> {
        let provider = self
            .provider_details
            .as_deref()
            .filter(|d| !d.invalid)
            .and_then(|d| d.writes.as_ref());
        self.cache_write_ttls
            .as_deref()
            .or_else(|| provider.map(|w| w.as_slice()))?
            .iter()
            .find(|w| w.ttl_seconds == ttl_seconds)
            .map(|w| w.tokens)
    }
    pub fn reasoning_tokens(&self) -> Option<u64> {
        self.provider_details
            .as_ref()?
            .reasoning_tokens
            .filter(|v| self.output_tokens.is_none_or(|n| *v <= n))
    }
    pub fn total_tokens(&self) -> Option<u64> {
        self.input_tokens?.checked_add(self.output_tokens?)
    }
    /// Partial cumulative snapshot: absent fields retain their previous values.
    /// Repeated identical usage events do not double-count tokens.
    pub fn merge(&mut self, update: Self) {
        let regressed = self.regresses(&update);
        let was_invalid = self.provider_details.as_ref().is_some_and(|d| d.invalid);
        macro_rules! replace { ($($field:ident),*) => {$(if update.$field.is_some() { self.$field = update.$field; })*}; }
        replace!(
            provider_details,
            modality_usage,
            input_tokens,
            output_tokens,
            cached_input_tokens,
            cache_creation_input_tokens,
            cache_write_ttls,
            units,
            tier,
            amount,
            currency
        );
        if regressed || was_invalid {
            self.details().invalid = true;
        }
        self.metadata.extend(update.metadata);
    }
    /// Observe an already parsed provider object; no second JSON parse for fused codecs.
    pub fn observe_ref(&mut self, protocol: &str, value: crate::json::Ref<'_>) -> Result<()> {
        let _ = value;
        match protocol {
            #[cfg(feature = "protocol-openai")]
            "openai" => crate::protocol::openai::observe_billing_ref(self, value),
            #[cfg(feature = "protocol-openai")]
            "openai-responses" => crate::protocol::responses::observe_billing_ref(self, value),
            #[cfg(feature = "protocol-anthropic")]
            "anthropic" => crate::protocol::anthropic::observe_billing_ref(self, value),
            #[cfg(feature = "protocol-gemini")]
            "gemini" => crate::protocol::gemini::observe_billing_ref(self, value),
            #[cfg(feature = "protocol-gemini")]
            "gemini-interactions" => {
                crate::protocol::interactions::observe_billing_ref(self, value)
            }
            #[cfg(feature = "protocol-typesafe")]
            "typesafe-systemone" => {
                crate::protocol::operations::typesafe::observe_billing_ref(self, value)
            }
            #[cfg(feature = "protocol-cloudflare")]
            "cloudflare-clairic" => {
                crate::protocol::operations::clairic::observe_billing_ref(self, value)
            }
            #[cfg(feature = "protocol-openai")]
            "openai-embeddings" | "cohere-embeddings" | "dashscope-embeddings" => {
                crate::protocol::operations::retrieval_usage::observe(protocol, self, value)
            }
            _ => Ok(()),
        }
    }
    pub fn observe(&mut self, protocol: &str, data: &[u8]) -> Result<()> {
        #[cfg(feature = "protocol-openai")]
        if matches!(
            protocol,
            "openai-embeddings" | "cohere-embeddings" | "dashscope-embeddings"
        ) {
            return crate::json::with_slice(data, |v| self.observe_ref(protocol, v));
        }
        // Billing is opt-in. Avoid JSON parsing for ordinary text deltas. Escapes
        // fall back to parsing so escaped usage keys cannot disappear silently.
        if data.is_empty()
            || data == b"[DONE]"
            || ![
                "openai",
                "openai-responses",
                "anthropic",
                "gemini",
                "gemini-interactions",
                "typesafe-systemone",
                "cloudflare-clairic",
            ]
            .contains(&protocol)
        {
            return Ok(());
        }
        if memchr::memmem::find(data, b"usage").is_none() && memchr::memchr(b'\\', data).is_none() {
            return Ok(());
        }
        match protocol {
            #[cfg(feature = "protocol-openai")]
            "openai" => crate::protocol::openai::observe_billing(self, data),
            #[cfg(feature = "protocol-openai")]
            "openai-responses" => crate::json::with_slice(data, |v| {
                crate::protocol::responses::observe_billing_ref(self, v)
            }),
            #[cfg(feature = "protocol-anthropic")]
            "anthropic" => crate::protocol::anthropic::observe_billing(self, data),
            #[cfg(feature = "protocol-gemini")]
            "gemini" => crate::protocol::gemini::observe_billing(self, data),
            #[cfg(feature = "protocol-gemini")]
            "gemini-interactions" => crate::json::with_slice(data, |v| {
                crate::protocol::interactions::observe_billing_ref(self, v)
            }),
            #[cfg(feature = "protocol-typesafe")]
            "typesafe-systemone" => crate::json::with_slice(data, |v| {
                crate::protocol::operations::typesafe::observe_billing_ref(self, v)
            }),
            #[cfg(feature = "protocol-cloudflare")]
            "cloudflare-clairic" => crate::json::with_slice(data, |v| {
                crate::protocol::operations::clairic::observe_billing_ref(self, v)
            }),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BillingInput<'a> {
    pub protocol: &'a str,
    /// "response" (full upstream JSON) or "sse" (one upstream SSE event).
    pub source: &'a str,
    pub data: &'a [u8],
    pub event: Option<&'a str>,
}

#[cfg(all(
    test,
    any(
        feature = "protocol-anthropic",
        all(feature = "protocol-openai", feature = "protocol-gemini")
    )
))]
mod tests {
    use super::*;
    #[test]
    #[cfg(feature = "protocol-anthropic")]
    fn partial_snapshots_and_duplicates_do_not_accumulate() {
        let mut b = BillingRecord::default();
        b.observe("anthropic", br#"{"type":"message_start","message":{"usage":{"input_tokens":3,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":0}}}"#).unwrap();
        for _ in 0..2 {
            b.observe("anthropic", br#"{"usage":{"output_tokens":5}}"#)
                .unwrap();
        }
        assert_eq!(b.input_tokens, Some(9));
        assert_eq!(b.output_tokens, Some(5));
        assert_eq!(b.total_tokens(), Some(14));
        assert_eq!(b.cached_input_tokens, Some(4));
    }
    #[test]
    #[cfg(feature = "protocol-anthropic")]
    fn anthropic_partial_input_snapshots_preserve_cached_totals() {
        let mut b = BillingRecord::default();
        b.observe(
            "anthropic",
            br#"{"usage":{"input_tokens":3,"cache_read_input_tokens":4}}"#,
        )
        .unwrap();
        b.observe(
            "anthropic",
            br#"{"usage":{"input_tokens":3,"output_tokens":2}}"#,
        )
        .unwrap();
        assert_eq!(b.input_tokens, Some(7));
        b.observe(
            "anthropic",
            br#"{"usage":{"cache_creation_input_tokens":2}}"#,
        )
        .unwrap();
        assert_eq!(b.input_tokens, Some(9));
        assert_eq!(b.total_tokens(), Some(11));
    }

    #[test]
    #[cfg(all(feature = "protocol-openai", feature = "protocol-gemini"))]
    fn escaped_usage_and_provider_metadata_are_observed() {
        let mut b = BillingRecord::default();
        b.observe(
            "openai",
            br#"{"us\u0061ge":{"prompt_tokens":2,"completion_tokens":3}}"#,
        )
        .unwrap();
        assert_eq!(b.total_tokens(), Some(5));
        b.observe("gemini", br#"{"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":4,"cachedContentTokenCount":2}}"#).unwrap();
        assert_eq!(b.total_tokens(), Some(11));
        assert_eq!(b.cached_input_tokens, Some(2));
    }
}
