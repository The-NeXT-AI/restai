//! Bounded event helpers, independent of the native plugin runtime.
use crate::{Error, Result, sse::Event};
pub fn append_events(
    out: &mut Vec<Event>,
    events: Vec<Event>,
    size: &mut usize,
    max: usize,
) -> Result<()> {
    for event in events {
        let next = size.saturating_add(event.encoded_len()?);
        if next > max || out.len() >= 1024 {
            return Err(Error::Limit("encoded event batch"));
        }
        *size = next;
        out.push(event);
    }
    Ok(())
}
pub fn validate_events(events: &[Event], max: usize) -> Result<()> {
    let size = events
        .iter()
        .try_fold(0usize, |size, event| -> Result<usize> {
            Ok(size.saturating_add(event.encoded_len()?))
        })?;
    if size > max || events.len() > 1024 {
        return Err(Error::Limit("encoded event batch"));
    }
    Ok(())
}
