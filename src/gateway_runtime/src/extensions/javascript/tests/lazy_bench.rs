use super::*;
use rquickjs::{Context, Runtime};
use serde_json::json;
use std::{hint::black_box, sync::Arc, time::Instant};
#[test]
#[ignore = "explicit release-only bridge microbenchmark, not an HTTP benchmark"]
fn large_tree_partial_access_benchmark() {
    let input = json!({"model":"test","messages":(0..512).map(|i|json!({"role":"user","content":format!("{i}{}","x".repeat(128)),"metadata":{"index":i,"enabled":true}})).collect::<Vec<_>>()});
    let input = Arc::new(input);
    for (name, source) in [
        ("unread", "()=>null"),
        ("read_model", "v=>v.model"),
        ("read_one", "v=>v.messages[0].content"),
        ("echo", "v=>v"),
        ("edit_model", "v=>{v.model='changed';return v}"),
        ("wrap_subtree", "v=>({messages:v.messages})"),
    ] {
        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
        for round in 0..5 {
            for mode in if round % 2 == 0 { [0, 1, 2] } else { [2, 1, 0] } {
                let rt = Runtime::new().unwrap();
                let cx = Context::full(&rt).unwrap();
                let elapsed = cx.with(|ctx| {
                    install(&ctx).unwrap();
                    let store = Store::new(16 * 1024 * 1024);
                    let f: Function = ctx.eval(source).unwrap();
                    let run = || {
                        let mut b = Budget::new(1024 * 1024);
                        let (v, registry) = match mode {
                            0 => (bridge::to_js(&ctx, &*input, &mut b).unwrap(), None),
                            1 => (to_js(&ctx, &*input, &mut b, &store).unwrap(), None),
                            _ => super::super::shared::to_js(&ctx, &input, &mut b, &store).unwrap(),
                        };
                        let result: Value = f.call((v,)).unwrap();
                        black_box(
                            bridge::from_js_reusing::<serde_json::Value>(
                                result,
                                1024 * 1024,
                                registry.as_deref(),
                            )
                            .unwrap(),
                        );
                    };
                    for _ in 0..20 {
                        run();
                    }
                    ctx.run_gc();
                    let start = Instant::now();
                    for _ in 0..200 {
                        run();
                    }
                    start.elapsed().as_secs_f64() * 1e6 / 200.0
                });
                samples[mode].push(elapsed);
            }
        }
        for values in &mut samples {
            values.sort_by(f64::total_cmp);
        }
        println!(
            "lazy_bridge_micro name={name} eager_us={:.3} arena_us={:.3} shared_us={:.3} eager_samples={:?} arena_samples={:?} shared_samples={:?}",
            samples[0][2], samples[1][2], samples[2][2], samples[0], samples[1], samples[2]
        );
    }
}
