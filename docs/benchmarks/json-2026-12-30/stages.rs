#[cfg(not(october))]
use restai_kernel::protocol::compatibility::{Conversion, provider_buffer};
use restai_kernel::{
    json,
    protocol::{BuiltinAdapter, ProtocolAdapter, WireProtocol},
};
use std::{hint::black_box, time::Instant};
fn measure<T>(name: &str, mut f: impl FnMut() -> T) {
    for _ in 0..500 {
        black_box(f());
    }
    let mut ns = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..20000 {
            black_box(f());
        }
        ns.push(start.elapsed().as_nanos() / 20000);
    }
    ns.sort_unstable();
    println!("{name} {} {ns:?}", ns[3]);
}
fn main() {
    let chat = &BuiltinAdapter(WireProtocol::Openai) as &dyn ProtocolAdapter;
    let anth = &BuiltinAdapter(WireProtocol::Anthropic) as &dyn ProtocolAdapter;
    let mut request=format!(r#"{{"max_tokens":32768,"messages":[{{"content":"{}","role":"user"}}],"model":"mock-model","stream":false}}"#,"x".repeat(256)).into_bytes();
    let mut response=br#"{"content":[{"text":"hello world","type":"text"}],"id":"msg_bench","model":"mock-model","role":"assistant","stop_reason":"end_turn","stop_sequence":null,"type":"message","usage":{"input_tokens":5,"output_tokens":2}}"#.to_vec();
    let path = "/v1/chat/completions";
    let (_, r) = chat.decode_request_buffer(&mut request, path).unwrap();
    let c = anth.decode_response_buffer(&mut response).unwrap();
    measure("request_decode_strict", || {
        chat.decode_request_buffer(black_box(&mut request), path)
            .unwrap()
    });
    #[cfg(not(october))]
    {
        let mut body = json::from_mut_slice(&mut request).unwrap();
        measure("compat_prepare", || {
            Conversion::prepare("openai", Some("anthropic"), black_box(&mut body)).unwrap()
        });
        measure("request_decode_compat", || {
            let mut input = json::from_mut_slice(black_box(&mut request)).unwrap();
            let meta = chat.request_metadata(&input, path).unwrap();
            let plan = Conversion::prepare("openai", Some("anthropic"), &mut input).unwrap();
            let mut r = chat.decode_request(input).unwrap();
            Conversion::adapt_request("anthropic", &mut r, false);
            (meta, plan, r)
        });
        let mut data = bytes::BytesMut::from(response.as_slice());
        measure("provider_check", || {
            provider_buffer("anthropic", black_box(&mut data)).unwrap()
        });
    }
    measure("request_encode", || {
        json::to_vec(&anth.encode_request(black_box(&r)).unwrap()).unwrap()
    });
    measure("response_decode", || {
        anth.decode_response_buffer(black_box(&mut response))
            .unwrap()
    });
    measure("response_encode", || {
        json::to_vec(&chat.encode_response_at(black_box(&c), 1700000000).unwrap()).unwrap()
    });
}
