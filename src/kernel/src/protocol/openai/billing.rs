//! Cumulative usage extraction owned by this protocol module.
use crate::{Result, billing::BillingRecord};
pub(crate) fn observe(previous: &mut BillingRecord, data: &[u8]) -> Result<()> {
    crate::json::with_slice(data, |v| observe_ref(previous, v))
}
pub(crate) fn observe_ref(previous: &mut BillingRecord, v: crate::json::Ref<'_>) -> Result<()> {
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
