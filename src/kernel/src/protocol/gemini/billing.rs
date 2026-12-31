//! Google GenerateContent UsageMetadata (official API reference, checked 2026-10-17).
//! Billable input includes tool-use prompts; output includes thinking. The total
//! is prompt + tool-use prompt + thoughts + candidates, not text candidates alone.
use crate::{Result, billing::BillingRecord, json::Ref};
pub(crate) fn token_counts(usage: Ref<'_>) -> Result<(Option<u64>, Option<u64>)> {
    let total = crate::billing::count(usage, "totalTokenCount")?;
    let add = |base: &str, extra: &str| -> Result<(Option<u64>, bool)> {
        let extra = crate::billing::count(usage, extra)?.unwrap_or(0);
        let base = crate::billing::count(usage, base)?;
        let inferred = base.is_none() && extra > 0;
        if inferred && total.is_none() {
            return Err(crate::Error::Protocol(
                "incomplete Gemini billable counter".into(),
            ));
        }
        let amount = base
            .or(inferred.then_some(0))
            .map(|n| {
                n.checked_add(extra)
                    .ok_or(crate::Error::Limit("provider usage overflow"))
            })
            .transpose()?;
        Ok((amount, inferred))
    };
    let (input, implicit_input) = add("promptTokenCount", "toolUsePromptTokenCount")?;
    let (output, implicit_output) = add("candidatesTokenCount", "thoughtsTokenCount")?;
    match (input, output, total) {
        (Some(i), Some(o), Some(total)) if i.checked_add(o) != Some(total) => {
            return Err(crate::Error::Protocol(
                "inconsistent Gemini total usage".into(),
            ));
        }
        (None, _, _) | (_, None, _) if implicit_input || implicit_output => {
            return Err(crate::Error::Protocol(
                "incomplete Gemini billable counter".into(),
            ));
        }
        _ => {}
    }
    Ok((input, output))
}
pub(crate) fn observe(previous: &mut BillingRecord, data: &[u8]) -> Result<()> {
    crate::json::with_slice(data, |v| observe_ref(previous, v))
}
pub(crate) fn observe_ref(previous: &mut BillingRecord, v: Ref<'_>) -> Result<()> {
    let usage = v.at("usageMetadata");
    if !usage.is_null() {
        previous.check_keys(v, &["usageMetadata"]);
        if let Some(n) = usage.at("thoughtsTokenCount").as_u64() {
            previous.details().reasoning_tokens = Some(n);
        }
        previous.check_keys(
            usage,
            &[
                "promptTokenCount",
                "toolUsePromptTokenCount",
                "candidatesTokenCount",
                "thoughtsTokenCount",
                "totalTokenCount",
                "cachedContentTokenCount",
            ],
        );
        previous.modality_usage =
            crate::protocol::realtime::gemini_http_usage(&serde_json::to_value(usage)?).ok();
    }
    let (input_tokens, output_tokens) = token_counts(usage)?;
    previous.merge(BillingRecord {
        input_tokens,
        output_tokens,
        cached_input_tokens: crate::billing::count(usage, "cachedContentTokenCount")?,
        ..Default::default()
    });
    Ok(())
}
