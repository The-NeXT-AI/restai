use restai_kernel::{
    protocol::{BuiltinAdapter, ProtocolAdapter, ResponseContext, WireProtocol},
    sse::Event,
};
use serde_json::json;
use std::{hint::black_box, time::Instant};
fn measure(name: &str, mut f: impl FnMut()) {
    for _ in 0..1000 {
        f()
    }
    let mut ns = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..200000 {
            f()
        }
        ns.push(start.elapsed().as_nanos() / 200000);
    }
    ns.sort_unstable();
    println!("{name} {} {ns:?}", ns[3]);
}
fn main() {
    let src = BuiltinAdapter(WireProtocol::Anthropic);
    let dst = BuiltinAdapter(WireProtocol::Openai);
    for pad in [false, true] {
        let req=dst.decode_request(json!({"model":"m","stream":true,"stream_options":{"include_obfuscation":pad},"messages":[{"role":"user","content":"hi"}]})).unwrap();
        let mut dec = src.stream_decoder(1 << 20);
        let mut enc = dst.stream_encoder_at("mock-model", true, 1 << 20, 1700000000);
        enc.set_response_context(ResponseContext::new("openai", &req));
        let mut out = Vec::new();
        for v in [
            json!({"type":"message_start","message":{"id":"msg_bench","model":"mock-model"}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ] {
            dec.transcode_into(Event::json(None, &v).unwrap(), enc.as_mut(), &mut out)
                .unwrap();
        }
        let e=Event::json(Some("content_block_delta"),&json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"hello 00000. "},"index":0})).unwrap();
        measure(&format!("encode_pad_{pad}"), || {
            out.clear();
            enc.encode_text_into(black_box("hello 00000. "), &mut out)
                .unwrap();
            black_box(&out);
        });
        measure(&format!("transcode_pad_{pad}"), || {
            out.clear();
            dec.transcode_into(black_box(e.clone()), enc.as_mut(), &mut out)
                .unwrap();
            black_box(&out);
        });
    }
}
