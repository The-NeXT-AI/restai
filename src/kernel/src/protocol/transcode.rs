//! Async companion dispatch; native/native keeps borrowed fused conversion.
use super::{Delta, StreamDecoder, StreamEncoder};
use crate::{Result, sse::Event};

/// Native/native streams keep the original borrowed fused path. Only a JS/async
/// endpoint materializes canonical deltas and awaits the foreign runtime.
pub async fn transcode_event(
    decoder: &mut dyn StreamDecoder,
    encoder: &mut dyn StreamEncoder,
    event: Event,
    out: &mut Vec<Event>,
) -> Result<()> {
    if !decoder.asynchronous() && !encoder.asynchronous() {
        return decoder.transcode_into(event, encoder, out);
    }
    let deltas = if decoder.asynchronous() {
        decoder.decode_async(event).await?
    } else {
        decoder.decode(event)?
    };
    encode_deltas(encoder, deltas, out, usize::MAX).await
}
pub async fn finish_stream(
    decoder: &mut dyn StreamDecoder,
    encoder: &mut dyn StreamEncoder,
    out: &mut Vec<Event>,
) -> Result<()> {
    let deltas = if decoder.asynchronous() {
        decoder.finish_async().await?
    } else {
        decoder.finish()?
    };
    encode_deltas(encoder, deltas, out, usize::MAX).await
}
async fn encode_deltas(
    encoder: &mut dyn StreamEncoder,
    deltas: Vec<Delta>,
    out: &mut Vec<Event>,
    max: usize,
) -> Result<()> {
    if encoder.asynchronous() {
        out.extend(encoder.encode_many_async(deltas, max).await?);
        return Ok(());
    }
    let start = out.len();
    let mut size = 0usize;
    for delta in deltas {
        for event in encoder.encode(delta)? {
            size = size.saturating_add(event.encoded_len()?);
            if size > max || out.len().saturating_sub(start) >= 1024 {
                return Err(crate::Error::Limit("async protocol event expansion"));
            }
            out.push(event);
        }
    }
    Ok(())
}

/// Bound async expansion incrementally, before collecting a fragment's output.
pub async fn transcode_event_bounded(
    decoder: &mut dyn StreamDecoder,
    encoder: &mut dyn StreamEncoder,
    event: Event,
    out: &mut Vec<Event>,
    max: usize,
) -> Result<()> {
    if !decoder.asynchronous() && !encoder.asynchronous() {
        return decoder.transcode_into(event, encoder, out);
    }
    let deltas = if decoder.asynchronous() {
        decoder.decode_async(event).await?
    } else {
        decoder.decode(event)?
    };
    let used = out
        .iter()
        .try_fold(0usize, |n, e| e.encoded_len().map(|s| n.saturating_add(s)))?;
    encode_deltas(encoder, deltas, out, max.saturating_sub(used)).await
}
