//! Cumulative usage extraction owned by this protocol module.
use crate::{Result, billing::BillingRecord};
pub(crate) fn observe(previous: &mut BillingRecord, data: &[u8]) -> Result<()> {
    crate::json::with_slice(data, |v| observe_ref(previous, v))
}
pub(crate) fn observe_ref(previous: &mut BillingRecord, v: crate::json::Ref<'_>) -> Result<()> {
    let mut record = BillingRecord::default();
    let usage = v
        .get("usage")
        .unwrap_or_else(|| v.at("message").at("usage"));
    let n = |key| crate::billing::count(usage, key);
    record.cached_input_tokens = n("cache_read_input_tokens")?;
    record.cache_creation_input_tokens = n("cache_creation_input_tokens")?;
    let cached = record
        .cached_input_tokens
        .or(previous.cached_input_tokens)
        .unwrap_or(0);
    let created = record
        .cache_creation_input_tokens
        .or(previous.cache_creation_input_tokens)
        .unwrap_or(0);
    let base = n("input_tokens")?.or_else(|| {
        previous.input_tokens.map(|total| {
            total
                .saturating_sub(previous.cached_input_tokens.unwrap_or(0))
                .saturating_sub(previous.cache_creation_input_tokens.unwrap_or(0))
        })
    });
    record.input_tokens = base.map(|n| n.saturating_add(cached).saturating_add(created));
    record.output_tokens = n("output_tokens")?;
    if !usage.is_null() {
        previous.check_keys(v, &["usage", "message"]);
        previous.check_keys(v.at("message"), &["usage"]);
        previous.check_keys(
            usage,
            &[
                "input_tokens",
                "output_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
                "cache_creation",
            ],
        );
        let old_base = previous
            .input_tokens
            .and_then(|i| i.checked_sub(previous.cached_input_tokens.unwrap_or(0)))
            .and_then(|i| i.checked_sub(previous.cache_creation_input_tokens.unwrap_or(0)));
        if base.zip(old_base).is_some_and(|(new, old)| new < old)
            || base.is_some_and(|n| {
                n.checked_add(cached)
                    .and_then(|t| t.checked_add(created))
                    .is_none()
            })
        {
            previous.details().invalid = true;
        }
    }
    if let Some(writes) = usage.get("cache_creation") {
        previous.observe_write_details(
            writes,
            [
                ("ephemeral_5m_input_tokens", 300),
                ("ephemeral_1h_input_tokens", 3600),
            ],
        );
    }
    previous.merge(record);
    Ok(())
}
