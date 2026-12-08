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

/// Bound async expansion when adding one event to an existing output.
/// For multiple input events, retain one budget with `transcode_event_with_budget`.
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
    let mut used = out.iter().try_fold(0usize, |n, e| {
        e.encoded_len().map(|size| n.saturating_add(size))
    })?;
    transcode_event_with_budget(decoder, encoder, event, out, &mut used, max).await
}

/// `used` holds the wire bytes already in `out` for an async batch. Start at
/// zero for an empty output and keep it across input events. The native fused
/// path leaves size checking to the caller's batch validation as before.
pub async fn transcode_event_with_budget(
    decoder: &mut dyn StreamDecoder,
    encoder: &mut dyn StreamEncoder,
    event: Event,
    out: &mut Vec<Event>,
    used: &mut usize,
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
    if encoder.asynchronous() {
        let events = encoder
            .encode_many_async(deltas, max.saturating_sub(*used))
            .await?;
        crate::events::append_events(out, events, used, max)?;
    } else {
        for delta in deltas {
            crate::events::append_events(out, encoder.encode(delta)?, used, max)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{FutureExt, future::BoxFuture};

    struct Decoder;
    impl StreamDecoder for Decoder {
        fn decode(&mut self, _: Event) -> Result<Vec<Delta>> {
            Ok(vec![Delta::Text("x".into())])
        }
        fn finish(&mut self) -> Result<Vec<Delta>> {
            Ok(Vec::new())
        }
    }
    #[derive(Default)]
    struct Encoder(Vec<usize>);
    impl StreamEncoder for Encoder {
        fn encode(&mut self, _: Delta) -> Result<Vec<Event>> {
            unreachable!("async encoder")
        }
        fn asynchronous(&self) -> bool {
            true
        }
        fn encode_many_async<'a>(
            &'a mut self,
            _: Vec<Delta>,
            max: usize,
        ) -> BoxFuture<'a, Result<Vec<Event>>> {
            self.0.push(max);
            // Deliberately ignore the limit: the caller must still bound the result.
            Box::pin(async { Ok(vec![Event::data("x")]) })
        }
    }

    #[test]
    fn async_batch_charges_only_new_output_and_enforces_total_limit() {
        let (mut decoder, mut encoder) = (Decoder, Encoder::default());
        let (mut out, mut used) = (Vec::new(), 0);
        let len = Event::data("x").encoded_len().unwrap();
        for i in 0..3 {
            let result = transcode_event_with_budget(
                &mut decoder,
                &mut encoder,
                Event::data("in"),
                &mut out,
                &mut used,
                len * 2,
            )
            .now_or_never()
            .unwrap();
            assert_eq!(result.is_ok(), i < 2);
        }
        assert_eq!(encoder.0, [len * 2, len, 0]);
        assert_eq!(out.len(), 2);
        assert_eq!(used, len * 2);
    }
}
