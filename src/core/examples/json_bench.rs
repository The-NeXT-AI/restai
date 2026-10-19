//! Reproducible warm JSON/request + SSE conversion microbench, not gateway RPS.
use bytes::Bytes;
use restai::{
    protocol::{BuiltinAdapter, ProtocolAdapter, WireProtocol},
    sse::Event,
};
use serde_json::{Value, json};
use std::{hint::black_box, time::Instant};
fn measure(name: &str, n: usize, mut f: impl FnMut()) {
    for _ in 0..1000 {
        f();
    }
    let mut samples = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        for _ in 0..n {
            f();
        }
        samples.push(start.elapsed().as_secs_f64() * 1e9 / n as f64);
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "{name}: median_ns={:.1} ns_per_op samples={samples:?}",
        samples[2]
    );
}
fn main() {
    println!(
        "simd-json backend={:?}",
        simd_json::Deserializer::algorithm()
    );
    let n = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(100000);
    for size in [256, 16384, 262144] {
        let raw=serde_json::to_vec(&json!({"model":"client","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"x".repeat(size)}]})).unwrap();
        measure(
            &format!("request_legacy_{size}"),
            n.min(2000000 / size + 100),
            || {
                let mut v: Value = serde_json::from_slice(black_box(&raw)).unwrap();
                black_box(serde_json::to_vec(&v).unwrap());
                v["model"] = json!("provider");
                black_box(serde_json::to_vec(&v).unwrap());
            },
        );
    }
    for size in [256, 16384, 262144] {
        let raw=Bytes::from(serde_json::to_vec(&json!({"model":"client","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"x".repeat(size)}]})).unwrap());
        let iterations = n.min(2000000 / size + 100);
        measure(&format!("request_scan_{size}"), iterations, || {
            black_box(restai::json::raw::scan(black_box(&raw), None).unwrap());
        });
        let cached = Bytes::from_static(br#""provider""#);
        measure(&format!("request_cached_splice_{size}"), iterations, || {
            let meta = restai::json::raw::scan(black_box(&raw), None).unwrap();
            black_box(
                restai::json::raw::rewrite_cached(
                    raw.clone(),
                    &meta,
                    Some(("provider", &cached)),
                    None,
                    1048576,
                )
                .unwrap(),
            );
        });
        measure(&format!("request_splice_{size}"), iterations, || {
            let meta = restai::json::raw::scan(black_box(&raw), None).unwrap();
            black_box(
                restai::json::raw::rewrite(raw.clone(), &meta, Some("provider"), None, 1048576)
                    .unwrap(),
            );
        });
    }
    let source = BuiltinAdapter(WireProtocol::Anthropic);
    let target = BuiltinAdapter(WireProtocol::Openai);
    let mut decoder = source.stream_decoder(1048576);
    // Keep the native benchmark payload identical to the pre-split clock behavior.
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut encoder = target.stream_encoder_at("client", false, 1048576, created_at);
    for delta in decoder.decode(Event::json(Some("message_start"),&json!({"type":"message_start","message":{"id":"msg_a","model":"upstream","usage":{"input_tokens":1}}})).unwrap()).unwrap(){black_box(encoder.encode(delta).unwrap());}
    for delta in decoder.decode(Event::json(Some("content_block_start"),&json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})).unwrap()).unwrap(){black_box(encoder.encode(delta).unwrap());}
    let event=Event::json(Some("content_block_delta"),&json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello 世界\n"}})).unwrap();
    measure("anthropic_to_openai_token", n, || {
        for delta in decoder.decode(black_box(event.clone())).unwrap() {
            let events = encoder.encode(delta).unwrap();
            for e in events {
                black_box(e.encode().unwrap());
            }
        }
    });
    measure("anthropic_to_openai_fused", n, || {
        for e in decoder
            .transcode(black_box(event.clone()), encoder.as_mut())
            .unwrap()
        {
            black_box(e.encode().unwrap());
        }
    });
    let mut pending = Vec::with_capacity(1);
    measure("anthropic_to_openai_reused_output", n, || {
        decoder
            .transcode_into(black_box(event.clone()), encoder.as_mut(), &mut pending)
            .unwrap();
        for e in pending.drain(..) {
            black_box(e.encode().unwrap());
        }
    });
}
