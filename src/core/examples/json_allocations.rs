//! Allocation instrumentation is dev-only; production allocator is unchanged.
use bytes::Bytes;
use restai::{
    json::{self, raw},
    protocol::{BuiltinAdapter, ProtocolAdapter, WireProtocol},
    sse::Event,
};
use serde_json::{Value, json as j};
use std::hint::black_box;
fn show(name: &str, mut f: impl FnMut()) {
    for _ in 0..100 {
        f();
    }
    let n = 1000;
    let info = allocation_counter::measure(|| {
        for _ in 0..n {
            f();
        }
    });
    println!(
        "{name}: allocations/op={:.2} allocated_bytes/op={:.1}",
        info.count_total as f64 / n as f64,
        info.bytes_total as f64 / n as f64
    );
}
fn main() {
    let raw = Bytes::from(
        serde_json::to_vec(
            &j!({"model":"client","stream":true,"messages":[{"content":"x".repeat(16384)}]}),
        )
        .unwrap(),
    );
    let cached = Bytes::from_static(br#""provider""#);
    show("legacy_owned_request", || {
        let mut v: Value = serde_json::from_slice(black_box(&raw)).unwrap();
        black_box(serde_json::to_vec(&v).unwrap());
        v["model"] = j!("provider");
        black_box(serde_json::to_vec(&v).unwrap());
    });
    show("scan_and_cached_splice", || {
        let m = raw::scan(black_box(&raw), None).unwrap();
        black_box(
            raw::rewrite_cached(raw.clone(), &m, Some(("provider", &cached)), None, 1048576)
                .unwrap(),
        );
    });
    let mut mutable = r#"{"text":"hello 世界","index":0}"#.as_bytes().to_vec();
    show("warm_borrowed_tape", || {
        json::with_tape(&mut mutable, |v| {
            black_box(v.at("text").as_str());
            Ok(())
        })
        .unwrap();
    });
    let mut decoder = BuiltinAdapter(WireProtocol::Anthropic).stream_decoder(4096);
    // Keep the native benchmark payload identical to the pre-split clock behavior.
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut encoder =
        BuiltinAdapter(WireProtocol::Openai).stream_encoder_at("client", false, 4096, created_at);
    for value in [
        j!({"type":"message_start","message":{"id":"m","model":"t"}}),
        j!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
    ] {
        black_box(
            decoder
                .transcode(
                    Event::json(value["type"].as_str(), &value).unwrap(),
                    encoder.as_mut(),
                )
                .unwrap(),
        );
    }
    let event=Event::json(Some("content_block_delta"),&j!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello 世界"}})).unwrap();
    show("fused_anthropic_to_openai", || {
        for event in decoder.transcode(event.clone(), encoder.as_mut()).unwrap() {
            black_box(event.encode().unwrap());
        }
    });
    let mut pending = Vec::with_capacity(1);
    show("fused_reused_output", || {
        decoder
            .transcode_into(event.clone(), encoder.as_mut(), &mut pending)
            .unwrap();
        for event in pending.drain(..) {
            black_box(event.encode().unwrap());
        }
    });
}
