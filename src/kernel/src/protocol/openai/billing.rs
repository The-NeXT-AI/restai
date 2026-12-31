//! Cumulative usage extraction owned by this protocol module.
use crate::{Result, billing::BillingRecord};
pub(crate) fn observe(previous: &mut BillingRecord, data: &[u8]) -> Result<()> {
    crate::json::with_slice(data, |v| observe_ref(previous, v))
}
pub(crate) fn observe_ref(previous: &mut BillingRecord, v: crate::json::Ref<'_>) -> Result<()> {
    let mut record = BillingRecord::default();
    let usage = v.at("usage");
    if !usage.is_null() {
        previous.check_keys(v, &["usage"]);
        if let Some(n) = usage
            .at("completion_tokens_details")
            .at("reasoning_tokens")
            .as_u64()
        {
            previous.details().reasoning_tokens = Some(n);
        }
        previous.check_keys(
            usage,
            &[
                "prompt_tokens",
                "completion_tokens",
                "total_tokens",
                "prompt_tokens_details",
                "completion_tokens_details",
                "prompt_cache_hit_tokens",
                "prompt_cache_miss_tokens",
            ],
        );
        previous.check_keys(
            usage.at("prompt_tokens_details"),
            &["cached_tokens", "cache_write_tokens"],
        );
        // The detailed inspector requires BOTH detail objects. A plain text
        // counter snapshot cannot yield modality usage, so don't allocate a DOM
        // merely to discover that a mandatory field is missing. Still clear the
        // previous snapshot exactly as a failed inspection did before.
        previous.modality_usage = if usage.get("prompt_tokens_details").is_some()
            && usage.get("completion_tokens_details").is_some()
        {
            crate::protocol::realtime::openai_chat_usage(&serde_json::to_value(usage)?).ok()
        } else {
            None
        };
    }
    record.input_tokens = crate::billing::count(usage, "prompt_tokens")?;
    record.output_tokens = crate::billing::count(usage, "completion_tokens")?;
    record.cached_input_tokens =
        crate::billing::count(usage.at("prompt_tokens_details"), "cached_tokens")?;
    record.cache_creation_input_tokens =
        crate::billing::count(usage.at("prompt_tokens_details"), "cache_write_tokens")?;
    if usage.get("prompt_cache_hit_tokens").is_some()
        || usage.get("prompt_cache_miss_tokens").is_some()
    {
        let details = previous.details();
        for (key, field) in [
            ("prompt_cache_hit_tokens", &mut details.cache_hit),
            ("prompt_cache_miss_tokens", &mut details.cache_miss),
        ] {
            if let Some(value) = usage.get(key) {
                let next = value.as_u64();
                details.invalid |= next.is_none() || next < *field;
                *field = next;
            }
        }
    }
    if let Some(total) = usage.get("total_tokens")
        && let (Some(i), Some(o)) = (record.input_tokens, record.output_tokens)
        && (total.as_u64().is_none() || i.checked_add(o) != total.as_u64())
    {
        previous.details().invalid = true;
    }
    previous.merge(record);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    // Keep the pre-optimization implementation as an equality/allocation oracle.
    fn legacy(previous: &mut BillingRecord, v: crate::json::Ref<'_>) -> Result<()> {
        let mut record = BillingRecord::default();
        let usage = v.at("usage");
        if !usage.is_null() {
            previous.modality_usage =
                crate::protocol::realtime::openai_chat_usage(&serde_json::to_value(usage)?).ok();
        }
        record.input_tokens = crate::billing::count(usage, "prompt_tokens")?;
        record.output_tokens = crate::billing::count(usage, "completion_tokens")?;
        record.cached_input_tokens =
            crate::billing::count(usage.at("prompt_tokens_details"), "cached_tokens")?;
        previous.merge(record);
        Ok(())
    }
    #[test]
    fn token_only_inspection_matches_legacy_without_unused_dom_allocations() {
        let raw = br#"{"usage":{"prompt_tokens":64,"completion_tokens":256,"total_tokens":320}}"#;
        let mut actual = BillingRecord::default();
        let mut expected = BillingRecord::default();
        for _ in 0..100 {
            observe(&mut actual, raw).unwrap();
            crate::json::with_slice(raw, |v| legacy(&mut expected, v)).unwrap();
        }
        let before = allocation_counter::measure(|| {
            for _ in 0..1000 {
                crate::json::with_slice(raw, |v| legacy(&mut expected, v)).unwrap();
            }
        });
        let after = allocation_counter::measure(|| {
            for _ in 0..1000 {
                observe(&mut actual, raw).unwrap();
            }
        });
        assert_eq!(actual, expected);
        assert!(before.count_total > 0);
        assert_eq!(after.count_total, 0);
        println!(
            "plain usage: legacy allocations/1000={}, optimized allocations/1000={}",
            before.count_total, after.count_total
        );
    }
    #[test]
    fn missing_details_preserve_legacy_modality_reset_and_cache_semantics() {
        for raw in [
            r#"{}"#,
            r#"{"usage":null}"#,
            r#"{"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30}}"#,
            r#"{"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30,"prompt_tokens_details":{"cached_tokens":2}}}"#,
            r#"{"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30,"prompt_tokens_details":{},"completion_tokens_details":{"reasoning_tokens":0}}}"#,
            r#"{"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30,"prompt_tokens_details":{"audio_tokens":4},"completion_tokens_details":{"audio_tokens":8,"reasoning_tokens":2}}}"#,
            r#"{"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30,"prompt_tokens_details":null,"completion_tokens_details":null}}"#,
        ] {
            let seed = BillingRecord {
                modality_usage: Some(Default::default()),
                input_tokens: Some(1),
                output_tokens: Some(2),
                cached_input_tokens: Some(1),
                ..Default::default()
            };
            let mut actual = seed.clone();
            let mut expected = seed;
            observe(&mut actual, raw.as_bytes()).unwrap();
            crate::json::with_slice(raw.as_bytes(), |v| legacy(&mut expected, v)).unwrap();
            // The new reasoning breakdown is additional to the legacy fields.
            let event: serde_json::Value = serde_json::from_str(raw).unwrap();
            let reasoning = event
                .pointer("/usage/completion_tokens_details/reasoning_tokens")
                .and_then(serde_json::Value::as_u64);
            assert_eq!(actual.reasoning_tokens(), reasoning);
            if reasoning.is_some() {
                expected.details().reasoning_tokens = reasoning;
            }
            assert_eq!(actual, expected, "{raw}");
        }
    }
}
