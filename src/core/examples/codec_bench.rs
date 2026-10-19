//! Reproducible local codec smoke benchmark, not an NGINX comparison.
use restai::sse::Decoder;
fn main() {
    let wire =
        b"event: content_block_delta\ndata: {\"type\":\"text_delta\",\"text\":\"hello\"}\n\n";
    let count = std::env::args()
        .nth(1)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100_000);
    let mut decoder = Decoder::new(1024);
    let start = std::time::Instant::now();
    let mut events = 0usize;
    for _ in 0..count {
        events +=
            std::hint::black_box(decoder.push(std::hint::black_box(wire)).expect("valid SSE"))
                .len();
    }
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "events={events} elapsed={seconds:.3}s events/s={:.0} MiB/s={:.1}",
        events as f64 / seconds,
        (count * wire.len()) as f64 / seconds / 1048576.0
    );
    let bytes = bytes::Bytes::from_static(wire);
    let mut decoder = Decoder::new(1024);
    let mut output = Vec::with_capacity(1);
    let start = std::time::Instant::now();
    for _ in 0..count {
        decoder
            .push_bytes_into(std::hint::black_box(bytes.clone()), &mut output)
            .expect("valid SSE");
        std::hint::black_box(output.drain(..).next());
    }
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "bytes_into events={count} elapsed={seconds:.3}s events/s={:.0} MiB/s={:.1}",
        count as f64 / seconds,
        (count * wire.len()) as f64 / seconds / 1048576.0
    );
}
