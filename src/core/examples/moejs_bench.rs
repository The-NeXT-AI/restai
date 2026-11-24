//! Replay moejs's pinned new-api corpus through restai's public JS plugin API.
//! This measures the public Rust JavaScript filter API, not HTTP or the bare engine.
#[cfg(feature = "javascript")]
mod bench {
    use restai::{
        javascript::{self, ScriptConfig},
        plugin::{Filter, Registry, RequestContext},
    };
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::{
        collections::BTreeMap,
        hint::black_box,
        path::Path,
        sync::{Arc, Barrier},
        time::{Duration, Instant},
    };

    #[derive(Clone, Deserialize)]
    struct Case {
        plugin: String,
        name: String,
        input: Value,
        #[serde(default)]
        expected: Value,
        #[serde(default)]
        expected_error: String,
    }
    struct Worker {
        runtime: tokio::runtime::Runtime,
        filters: BTreeMap<String, Vec<Box<dyn Filter>>>,
        context: RequestContext,
    }
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }
    fn strip_nulls(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(k, v)| (k.clone(), strip_nulls(v)))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(strip_nulls).collect()),
            v => v.clone(),
        }
    }
    fn equivalent(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
            (Value::Object(a), Value::Object(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .all(|(k, v)| b.get(k).is_some_and(|w| equivalent(v, w)))
            }
            (Value::Array(a), Value::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(v, w)| equivalent(v, w))
            }
            _ => a == b,
        }
    }
    fn check(case: &Case, output: &Value, full: bool) {
        let label = &case.name;
        if !case.expected_error.is_empty() {
            assert_eq!(output["ok"], false, "{label}: expected throw, got {output}");
            assert_eq!(
                output["message"].as_str().unwrap(),
                case.expected_error,
                "{label}"
            );
            return;
        }
        assert_eq!(output["ok"], true, "{label}: {output}");
        let actual = &output["value"];
        if full {
            assert!(
                equivalent(&strip_nulls(&case.expected), &strip_nulls(actual)),
                "{label}\nexpected={}\nactual={actual}",
                case.expected
            );
        } else {
            // Same top-level shape check as upstream, allowing omitted null fields
            // exactly as the upstream JSONBoundary full comparison does.
            match (&case.expected, actual) {
                (Value::Object(a), Value::Object(b)) => assert!(
                    b.len() <= a.len() && b.len() >= a.values().filter(|v| !v.is_null()).count(),
                    "{label}: object shape"
                ),
                (Value::Array(a), Value::Array(b)) => assert_eq!(a.len(), b.len(), "{label}"),
                (Value::String(a), Value::String(b)) => assert_eq!(a.len(), b.len(), "{label}"),
                (Value::Number(_), Value::Number(_))
                | (Value::Bool(_), Value::Bool(_))
                | (Value::Null, Value::Null) => (),
                _ => panic!("{label}: shape differs: {actual}"),
            }
        }
    }
    impl Worker {
        fn new(registry: &Registry, keys: &[String]) -> Self {
            Self {
                runtime: runtime(),
                filters: keys
                    .iter()
                    .map(|key| {
                        (
                            key.clone(),
                            registry.filters(std::slice::from_ref(key)).unwrap(),
                        )
                    })
                    .collect(),
                context: RequestContext::new(1, "/moejs-benchmark".into()),
            }
        }
        fn call(&mut self, case: &Case) -> Value {
            let mut input = case.input.clone();
            self.runtime
                .block_on(
                    self.filters.get_mut(&case.plugin).unwrap()[0]
                        .on_response_async(&mut self.context, &mut input),
                )
                .unwrap();
            input
        }
        fn cold_call(&mut self, registry: &Registry, case: &Case) -> Value {
            let mut filters = registry
                .filters(std::slice::from_ref(&case.plugin))
                .unwrap();
            let mut input = case.input.clone();
            self.runtime.block_on(async {
                filters[0]
                    .on_response_async(&mut self.context, &mut input)
                    .await
                    .unwrap();
                filters[0].on_ws_close_async(&self.context).await.unwrap();
            });
            input
        }
        fn validate(&mut self, cases: &[Case]) {
            for c in cases {
                let out = self.call(c);
                check(c, &out, true);
            }
        }
        fn close(&mut self) {
            for filters in self.filters.values_mut() {
                self.runtime
                    .block_on(filters[0].on_ws_close_async(&self.context))
                    .unwrap();
            }
        }
    }
    pub fn main() {
        let args: Vec<_> = std::env::args().collect();
        assert!(
            args.len() >= 7,
            "moejs_bench DATA_DIR MODE WORKERS SECONDS ROUNDS KIND[suite|parallel|cold|validate]"
        );
        let root = Path::new(&args[1]);
        let mode = &args[2];
        let workers: usize = args[3].parse().unwrap();
        let duration = Duration::from_secs_f64(args[4].parse().unwrap());
        let rounds: usize = args[5].parse().unwrap();
        let kind = args[6].clone();
        let cases: Arc<Vec<Case>> = Arc::new(
            serde_json::from_slice(&std::fs::read(root.join("cases.json")).unwrap()).unwrap(),
        );
        let keys: Vec<String> = cases
            .iter()
            .map(|c| c.plugin.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let rt = runtime();
        let mut registry = Registry::builtins();
        let configs: Vec<_> = keys
            .iter()
            .map(|key| ScriptConfig {
                name: key.clone(),
                path: format!("{key}.js"),
                filter: true,
                execution: mode.clone(),
                ..Default::default()
            })
            .collect();
        rt.block_on(javascript::install(&mut registry, &configs, root))
            .unwrap();
        let registry = Arc::new(registry);
        let mut validation = Worker::new(&registry, &keys);
        validation.validate(&cases);
        validation.close();
        println!(
            "{}",
            json!({"validation_cases":cases.len(), "expected_throws":cases.iter().filter(|c|!c.expected_error.is_empty()).count(), "mode":mode, "full_check":"upstream JSONBoundary: strip null object members; numeric equality"})
        );
        if kind == "validate" {
            return;
        }
        for round in 0..rounds {
            let barrier = Arc::new(Barrier::new(workers + 1));
            let mut handles = Vec::new();
            for id in 0..workers {
                let (registry, cases, keys, barrier, kind) = (
                    registry.clone(),
                    cases.clone(),
                    keys.clone(),
                    barrier.clone(),
                    kind.clone(),
                );
                handles.push(std::thread::spawn(move || {
                    let mut worker = Worker::new(&registry, &keys);
                    worker.validate(&cases);
                    barrier.wait();
                    let start = Instant::now();
                    let mut cursor = id % cases.len();
                    let mut ops = 0u64;
                    let mut samples = Vec::with_capacity(1 << 16);
                    loop {
                        let case = &cases[cursor];
                        let call_start = (kind == "parallel").then(Instant::now);
                        let output = if kind == "cold" {
                            worker.cold_call(&registry, case)
                        } else {
                            worker.call(case)
                        };
                        if let Some(call_start) = call_start {
                            samples.push(call_start.elapsed().as_nanos() as u64);
                        }
                        check(case, &output, false);
                        black_box(output);
                        ops += 1;
                        cursor = (cursor + 1) % cases.len();
                        // Complete cycles preserve the same 269-case mixture.
                        if ops.is_multiple_of(cases.len() as u64) && start.elapsed() >= duration {
                            break;
                        }
                    }
                    let elapsed = start.elapsed().as_secs_f64();
                    worker.close();
                    (ops, elapsed, samples)
                }));
            }
            barrier.wait();
            let mut ops = 0;
            let mut elapsed = 0.0_f64;
            let mut samples = Vec::new();
            for h in handles {
                let (n, t, s) = h.join().unwrap();
                ops += n;
                elapsed = elapsed.max(t);
                samples.extend(s);
            }
            samples.sort_unstable();
            let percentile = |p: usize| {
                if samples.is_empty() {
                    Value::Null
                } else {
                    json!(samples[(samples.len() * p / 100).min(samples.len() - 1)])
                }
            };
            println!(
                "{}",
                json!({"engine":format!("restai-{mode}"), "kind":kind, "workers":workers, "round":round+1, "ops":ops, "seconds":elapsed, "ns_per_op":elapsed*1e9/ops as f64, "hooks_per_second":ops as f64/elapsed, "p50_ns":percentile(50), "p99_ns":percentile(99)})
            );
        }
    }
}
#[cfg(feature = "javascript")]
fn main() {
    bench::main();
}
#[cfg(not(feature = "javascript"))]
fn main() {
    panic!("enable javascript");
}
