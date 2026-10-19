//! Local JS extension microbench. Not HTTP throughput or p99.
#[cfg(feature = "javascript")]
#[allow(clippy::unit_arg)]
mod bench {

    use bytes::Bytes;
    use restai::{
        javascript::{self, ScriptConfig},
        plugin::{self, Filter, Registry, RequestContext},
        sse::Event,
    };
    use serde_json::{Value, json};
    use std::{hint::black_box, path::Path, time::Instant};
    const LIMIT: usize = 1024 * 1024;
    struct Native;
    impl Filter for Native {}
    fn event(size: usize) -> Event {
        Event {
            data: Bytes::from("x".repeat(size)),
            ..Default::default()
        }
    }
    fn ctx() -> RequestContext {
        RequestContext::new(1, "/v1/chat/completions".into())
    }
    async fn register(name: &str, source: &str) -> Registry {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/javascript-bench");
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.as_path();
        std::fs::write(dir.join(format!("{name}.js")), source).unwrap();
        let config = ScriptConfig {
            name: name.into(),
            path: format!("{name}.js"),
            filter: true,
            max_interrupts: 100000,
            execution: std::env::var("RESTAI_JS_EXECUTION").unwrap_or("isolated".into()),
            ..Default::default()
        };
        let mut registry = Registry::builtins();
        javascript::install(&mut registry, &[config], dir)
            .await
            .unwrap();
        registry
    }
    fn filters(r: &Registry, name: &str) -> Vec<Box<dyn Filter>> {
        r.filters(&[name.to_owned()]).unwrap()
    }
    fn report(name: &str, n: usize, mut f: impl FnMut()) {
        for _ in 0..10 {
            f();
        }
        let mut samples = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            for _ in 0..n {
                f();
            }
            samples.push(start.elapsed().as_secs_f64() * 1e6 / n as f64);
        }
        samples.sort_by(f64::total_cmp);
        let alloc = allocation_counter::measure(|| {
            for _ in 0..10 {
                f();
            }
        });
        println!(
            "{name}: median_us={:.3} p_sample_us=[{:.3},{:.3}] calling_thread_rust_allocs_per_op={:.1} calling_thread_rust_alloc_bytes_per_op={:.1}",
            samples[3],
            samples[0],
            samples[6],
            alloc.count_total as f64 / 10.0,
            alloc.bytes_total as f64 / 10.0
        );
    }
    fn rss() -> usize {
        let output = std::process::Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
    pub fn main() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        if std::env::args().nth(1).as_deref() == Some("rss") {
            rt.block_on(async {
                let r = register("rss", "export const hooks={on_event(){}};").await;
                let start = rss();
                println!("rss_baseline_kib={start}");
                let mut active = Vec::new();
                for n in 1..=64 {
                    let mut f = filters(&r, "rss");
                    black_box(
                        plugin::filter_events_async(&mut f, &mut ctx(), vec![event(16)], LIMIT)
                            .await
                            .unwrap(),
                    );
                    active.push(f);
                    if [1, 16, 32, 64].contains(&n) {
                        println!(
                            "rss_active_vms={n} rss_kib={} delta_kib={}",
                            rss(),
                            rss().saturating_sub(start)
                        );
                    }
                }
                let mut extra = filters(&r, "rss");
                println!(
                    "vm65_error={}",
                    plugin::filter_events_async(&mut extra, &mut ctx(), vec![event(16)], LIMIT)
                        .await
                        .unwrap_err()
                );
                drop(active);
                println!("rss_after_drop_kib={}", rss());
            });
            return;
        }
        let noop = rt.block_on(register(
            "noop",
            "export const hooks={on_request(){},on_event(){},on_billing(){}};",
        ));
        let echo = rt.block_on(register(
            "echo",
            "export const hooks={on_event(e){return [e];}};",
        ));
        let mut native: Vec<Box<dyn Filter>> = vec![Box::new(Native)];
        let mut context = ctx();
        let small = event(32);
        report("native_noop_sse_32", 20000, || {
            black_box(
                rt.block_on(plugin::filter_events_async(
                    &mut native,
                    &mut context,
                    vec![small.clone()],
                    LIMIT,
                ))
                .unwrap(),
            );
        });
        report("js_cold_noop_sse_32", 100, || {
            let mut f = filters(&noop, "noop");
            black_box(
                rt.block_on(plugin::filter_events_async(
                    &mut f,
                    &mut ctx(),
                    vec![small.clone()],
                    LIMIT,
                ))
                .unwrap(),
            );
            drop(f);
        });
        for size in [32, 256, 16 * 1024, 256 * 1024] {
            let payload = event(size);
            let mut f = filters(&noop, "noop");
            let mut c = ctx();
            rt.block_on(plugin::filter_events_async(
                &mut f,
                &mut c,
                vec![payload.clone()],
                LIMIT,
            ))
            .unwrap();
            report(
                &format!("js_warm_noop_sse_{size}"),
                if size > 65536 { 100 } else { 1000 },
                || {
                    black_box(
                        rt.block_on(plugin::filter_events_async(
                            &mut f,
                            &mut c,
                            vec![payload.clone()],
                            LIMIT,
                        ))
                        .unwrap(),
                    );
                },
            );
        }
        let mut f = filters(&echo, "echo");
        let mut c = ctx();
        rt.block_on(plugin::filter_events_async(
            &mut f,
            &mut c,
            vec![small.clone()],
            LIMIT,
        ))
        .unwrap();
        report("js_warm_echo_sse_32", 1000, || {
            black_box(
                rt.block_on(plugin::filter_events_async(
                    &mut f,
                    &mut c,
                    vec![small.clone()],
                    LIMIT,
                ))
                .unwrap(),
            );
        });
        for size in [0, 16 * 1024, 64 * 1024, 256 * 1024] {
            let name = format!("state_{size}");
            let source = format!(
                "export const hooks={{on_event(e,state){{state.blob??='x'.repeat({size});}}}};"
            );
            let r = rt.block_on(register(&name, &source));
            let mut f = filters(&r, &name);
            let mut c = ctx();
            rt.block_on(plugin::filter_events_async(
                &mut f,
                &mut c,
                vec![small.clone()],
                LIMIT,
            ))
            .unwrap();
            report(
                &format!("js_warm_state_{size}_sse_32"),
                if size > 65536 { 100 } else { 1000 },
                || {
                    black_box(
                        rt.block_on(plugin::filter_events_async(
                            &mut f,
                            &mut c,
                            vec![small.clone()],
                            LIMIT,
                        ))
                        .unwrap(),
                    );
                },
            );
        }
        {
            let r=rt.block_on(register("local_state","let local='x'.repeat(262144);export const hooks={on_event(){if(local.length!==262144)throw Error('bad');}};"));
            let mut f = filters(&r, "local_state");
            let mut c = ctx();
            rt.block_on(plugin::filter_events_async(
                &mut f,
                &mut c,
                vec![small.clone()],
                LIMIT,
            ))
            .unwrap();
            report("js_warm_vm_local_262144_sse_32", 1000, || {
                black_box(
                    rt.block_on(plugin::filter_events_async(
                        &mut f,
                        &mut c,
                        vec![small.clone()],
                        LIMIT,
                    ))
                    .unwrap(),
                );
            });
        }
        for size in [0, 16 * 1024, 256 * 1024] {
            let mut f = filters(&noop, "noop");
            let mut c = ctx();
            c.metadata.insert("blob".into(), json!("x".repeat(size)));
            rt.block_on(plugin::filter_events_async(
                &mut f,
                &mut c,
                vec![small.clone()],
                LIMIT,
            ))
            .unwrap();
            report(
                &format!("js_warm_context_{size}_sse_32"),
                if size > 65536 { 100 } else { 1000 },
                || {
                    black_box(
                        rt.block_on(plugin::filter_events_async(
                            &mut f,
                            &mut c,
                            vec![small.clone()],
                            LIMIT,
                        ))
                        .unwrap(),
                    );
                },
            );
        }
        for size in [256, 16 * 1024, 256 * 1024] {
            let mut f = filters(&noop, "noop");
            let mut c = ctx();
            let mut request =
                json!({"model":"m","messages":[{"role":"user","content":"x".repeat(size)}]});
            rt.block_on(f[0].on_request_async(&mut c, &mut request))
                .unwrap();
            report(
                &format!("js_warm_noop_request_{size}"),
                if size > 65536 { 100 } else { 1000 },
                || {
                    black_box(
                        rt.block_on(f[0].on_request_async(&mut c, &mut request))
                            .unwrap(),
                    );
                },
            );
        }
        for size in [32, 16 * 1024] {
            let mut f = filters(&noop, "noop");
            let mut c = ctx();
            let payload = "x".repeat(size);
            let packet = restai::billing::BillingInput {
                source: "sse",
                protocol: "custom",
                data: payload.as_bytes(),
                event: None,
            };
            rt.block_on(f[0].on_billing_async(&mut c, packet)).unwrap();
            report(&format!("js_warm_noop_billing_{size}"), 1000, || {
                black_box(rt.block_on(f[0].on_billing_async(&mut c, packet)).unwrap());
            });
        }
        let source = "export const hooks={on_event(e,state){state.text=(state.text??'')+e.data;}};";
        let r = rt.block_on(register("growing", source));
        for count in [100, 1000, 5000] {
            let mut samples = Vec::new();
            for _ in 0..3 {
                let mut f = filters(&r, "growing");
                let mut c = ctx();
                rt.block_on(plugin::filter_events_async(
                    &mut f,
                    &mut c,
                    vec![small.clone()],
                    LIMIT,
                ))
                .unwrap();
                let start = Instant::now();
                for _ in 0..count {
                    black_box(
                        rt.block_on(plugin::filter_events_async(
                            &mut f,
                            &mut c,
                            vec![small.clone()],
                            LIMIT,
                        ))
                        .unwrap(),
                    );
                }
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            samples.sort_by(f64::total_cmp);
            println!(
                "js_growing_state_events={count} final_payload_bytes={} median_total_ms={:.3}",
                32 * (count + 1),
                samples[1]
            );
        }
        let r=rt.block_on(register("append_growing","import {append} from 'restai:state';export const hooks={on_event(e,state){append(state,'text',e.data);}};"));
        for count in [100, 1000, 5000] {
            let mut samples = Vec::new();
            for _ in 0..3 {
                let mut f = filters(&r, "append_growing");
                let mut c = ctx();
                rt.block_on(plugin::filter_events_async(
                    &mut f,
                    &mut c,
                    vec![small.clone()],
                    LIMIT,
                ))
                .unwrap();
                let start = Instant::now();
                for _ in 0..count {
                    black_box(
                        rt.block_on(plugin::filter_events_async(
                            &mut f,
                            &mut c,
                            vec![small.clone()],
                            LIMIT,
                        ))
                        .unwrap(),
                    );
                }
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            samples.sort_by(f64::total_cmp);
            println!(
                "js_append_state_events={count} median_total_ms={:.3}",
                samples[1]
            );
        }
        let proto_source = include_str!("custom_protocol.js");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/javascript-bench");
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.as_path();
        std::fs::write(dir.join("protocol.js"), proto_source).unwrap();
        let mut r = Registry::builtins();
        let config = ScriptConfig {
            name: "protocol".into(),
            path: "protocol.js".into(),
            protocol: Some("custom".into()),
            execution: std::env::var("RESTAI_JS_EXECUTION").unwrap_or("isolated".into()),
            ..Default::default()
        };
        rt.block_on(javascript::install(&mut r, &[config], dir))
            .unwrap();
        let adapter = r.adapter("custom").unwrap();
        let request = json!({"model":"m","stream":true,"prompt":"hello"});
        report("js_protocol_cold_decode_request", 100, || {
            black_box(
                rt.block_on(adapter.decode_request_async(request.clone()))
                    .unwrap(),
            );
        });
        let mut decoder = adapter.stream_decoder(LIMIT);
        rt.block_on(decoder.decode_async(
            Event::json(Some("start"), &json!({"kind":"start","id":"i","model":"m"})).unwrap(),
        ))
        .unwrap();
        let text = Event::json(Some("text"), &json!({"kind":"text","text":"hello"})).unwrap();
        report("js_protocol_warm_decode_event", 1000, || {
            black_box(rt.block_on(decoder.decode_async(text.clone())).unwrap());
        });
        rt.block_on(async {
            let r = register(
                "busy",
                "export const hooks={on_event(){const end=Date.now()+30;while(Date.now()<end){}}};",
            )
            .await;
            let mut f = filters(&r, "busy");
            let mut c = ctx();
            plugin::filter_events_async(&mut f, &mut c, vec![event(16)], LIMIT)
                .await
                .unwrap();
            for _ in 0..5 {
                let start = Instant::now();
                let timer = tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    start.elapsed()
                });
                tokio::task::yield_now().await;
                plugin::filter_events_async(&mut f, &mut c, vec![event(16)], LIMIT)
                    .await
                    .unwrap();
                println!(
                    "worker_timer_1ms_with_busy_js_ms={:.3}",
                    timer.await.unwrap().as_secs_f64() * 1000.0
                );
            }
        });
        for (name, source) in [
            (
                "native_json_parse",
                "export const hooks={on_request(v){return JSON.parse(v.source).usage.input;},on_event(){}};",
            ),
            (
                "host_json_get",
                "import j from 'restai:json';export const hooks={on_request(v){return j.get(v.source,'/usage/input');},on_event(){}};",
            ),
            (
                "host_json_parse",
                "import j from 'restai:json';export const hooks={on_request(v){return j.parse(v.source).usage.input;},on_event(){}};",
            ),
        ] {
            let r = rt.block_on(register(name, source));
            let mut f = filters(&r, name);
            let mut c = ctx();
            let wire = json!({"usage":{"input":7},"ignored":(0..1000).map(|n|json!({"index":n,"value":"x".repeat(64)})).collect::<Vec<_>>()});
            let input = json!({"source":restai::json::to_string(&wire).unwrap()});
            // on_request result must remain JSON object in the gateway; this direct
            // hook measurement uses arbitrary Value output, restoring input per call.
            report(name, 100, || {
                let mut value = input.clone();
                black_box(
                    rt.block_on(f[0].on_request_async(&mut c, &mut value))
                        .unwrap(),
                );
            });
        }
        // A route using the same definition for protocol+filter shares 64 VM slots.
        let _: Option<Value> = None;
    }
}
#[cfg(feature = "javascript")]
fn main() {
    bench::main();
}
#[cfg(not(feature = "javascript"))]
fn main() {
    eprintln!("enable the javascript feature to run this benchmark");
}
