//! Opt-in release microbenchmarks. Every lookup updates real time and exact LRU.
use super::binding_cache::*;
use serde_json::{Value, json};
use std::{
    collections::hash_map::RandomState,
    num::NonZeroUsize,
    sync::{Arc, Barrier, Mutex},
    time::Instant,
};
fn key(n: u64) -> BindingKey {
    BindingKey {
        tenant: 1,
        credential: n,
        scope: 1,
    }
}
trait Cache: Send + Sync {
    fn touch(&self, n: u64);
}
impl Cache for BindingCache {
    fn touch(&self, n: u64) {
        if let Some(h) = self.lookup_and_touch(key(n)).unwrap() {
            std::hint::black_box(h);
        } else {
            self.publish_and_touch(
                key(n),
                BindingHandle {
                    target: n + 1,
                    version: 1,
                },
            )
            .unwrap();
        }
    }
}
struct FastReference {
    inner: Mutex<lru::LruCache<BindingKey, (BindingHandle, u64)>>,
    epoch: Instant,
}
impl Cache for FastReference {
    fn touch(&self, n: u64) {
        let mut c = self.inner.lock().unwrap();
        let now = self.epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        if let Some(e) = c.get_mut(&key(n)) {
            e.1 = now;
            std::hint::black_box(e.0);
        } else {
            c.put(
                key(n),
                (
                    BindingHandle {
                        target: n + 1,
                        version: 1,
                    },
                    now,
                ),
            );
        }
    }
}
struct Reference {
    inner: Mutex<lru::LruCache<BindingKey, (BindingHandle, u64), RandomState>>,
    epoch: Instant,
}
impl Cache for Reference {
    fn touch(&self, n: u64) {
        let mut c = self.inner.lock().unwrap();
        let now = self.epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        if let Some(e) = c.get_mut(&key(n)) {
            e.1 = now;
            std::hint::black_box(e.0);
        } else {
            c.put(
                key(n),
                (
                    BindingHandle {
                        target: n + 1,
                        version: 1,
                    },
                    now,
                ),
            );
        }
    }
}
fn run<C: Cache + 'static>(
    cache: Arc<C>,
    threads: usize,
    ops: usize,
    capacity: usize,
    workload: &str,
) -> Value {
    let gate = Arc::new(Barrier::new(threads + 1));
    let mut jobs = Vec::new();
    for worker in 0..threads {
        let cache = cache.clone();
        let gate = gate.clone();
        let workload = workload.to_owned();
        jobs.push(std::thread::spawn(move || {
            let mut seed = worker as u64 + 17;
            let mut samples = Vec::with_capacity(ops / 64 + 1);
            gate.wait();
            for i in 0..ops {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let n = match workload.as_str() {
                    "hot" => 0,
                    "churn" => capacity as u64 + (worker * ops + i) as u64,
                    "skewed" if seed % 10 < 9 => seed % 16,
                    _ => seed % capacity as u64,
                };
                if i % 64 == 0 {
                    let t = Instant::now();
                    cache.touch(n);
                    samples.push(t.elapsed().as_nanos() as u64);
                } else {
                    cache.touch(n);
                }
            }
            samples
        }));
    }
    let start = Instant::now();
    gate.wait();
    let mut samples = Vec::new();
    for job in jobs {
        samples.extend(job.join().unwrap());
    }
    let seconds = start.elapsed().as_secs_f64();
    samples.sort_unstable();
    json!({"threads":threads,"operations":threads*ops,"seconds":seconds,"ops_per_second":(threads*ops) as f64/seconds,
        "sample_stride":64,"latency_p50_ns":samples[samples.len()/2],"latency_p99_ns":samples[(samples.len()-1)*99/100],"latency_p999_ns":samples[(samples.len()-1)*999/1000]})
}
#[test]
#[ignore = "manual release compact/reference LRU benchmark; writes JSON to RESTAI_BINDING_BENCH_OUTPUT"]
fn compact_lru_benchmark() {
    let ops = std::env::var("RESTAI_BINDING_BENCH_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50000);
    let mut records = Vec::new();
    for capacity in [1024, 100000] {
        for workload in ["hot", "uniform", "skewed", "churn"] {
            for threads in [1, 2, 4, 8] {
                for round in 0..3 {
                    let compact = Arc::new(BindingCache::new(capacity).unwrap());
                    let reference = Arc::new(Reference {
                        inner: Mutex::new(lru::LruCache::with_hasher(
                            NonZeroUsize::new(capacity).unwrap(),
                            RandomState::new(),
                        )),
                        epoch: Instant::now(),
                    });
                    let fast = Arc::new(FastReference {
                        inner: Mutex::new(lru::LruCache::new(NonZeroUsize::new(capacity).unwrap())),
                        epoch: Instant::now(),
                    });
                    for n in 0..capacity as u64 {
                        let h = BindingHandle {
                            target: n + 1,
                            version: 1,
                        };
                        compact.publish(key(n), h).unwrap();
                        reference.inner.lock().unwrap().put(key(n), (h, 0));
                        fast.inner.lock().unwrap().put(key(n), (h, 0));
                    }
                    for implementation in if round % 2 == 0 {
                        ["compact", "reference", "reference_fast_hash"]
                    } else {
                        ["reference_fast_hash", "reference", "compact"]
                    } {
                        let mut row = if implementation == "compact" {
                            run(compact.clone(), threads, ops, capacity, workload)
                        } else if implementation == "reference" {
                            run(reference.clone(), threads, ops, capacity, workload)
                        } else {
                            run(fast.clone(), threads, ops, capacity, workload)
                        };
                        row["implementation"] = json!(implementation);
                        row["capacity"] = json!(capacity);
                        row["workload"] = json!(workload);
                        row["round"] = json!(round);
                        println!("{}", row);
                        records.push(row);
                    }
                }
            }
        }
    }
    let output = std::env::var("RESTAI_BINDING_BENCH_OUTPUT").expect("output path required");
    std::fs::write(output,serde_json::to_vec_pretty(&json!({"records":records,"node_bytes":std::mem::size_of::<BindingKey>()+std::mem::size_of::<BindingHandle>()+24,"note":"sampled benchmark latency, not sampled cache touches; all operations touch exact LRU and real monotonic time; global mutex retained"})).unwrap()).unwrap();
}
#[tokio::test]
#[ignore = "manual release durable binding cold/hot benchmark"]
async fn durable_binding_benchmark() {
    let mut c = super::binding_tests::config();
    c.routing.binding.as_mut().unwrap().capacity = 64;
    let bank = super::StateBank::default();
    let r = super::binding_tests::prepare(&c, &bank);
    let mut rows = Vec::new();
    for phase in ["create", "evicted_read", "warm"] {
        let mut samples = Vec::new();
        let total = Instant::now();
        for i in 0..1000 {
            let t = Instant::now();
            drop(
                super::binding_tests::select(&r, if phase == "warm" { 999 } else { i })
                    .await
                    .unwrap(),
            );
            samples.push(t.elapsed().as_nanos() as u64);
        }
        let seconds = total.elapsed().as_secs_f64();
        samples.sort_unstable();
        rows.push(json!({"phase":phase,"operations":1000,"ops_per_second":1000.0/seconds,"p50_ns":samples[500],"p99_ns":samples[989]}));
    }
    let output = std::env::var("RESTAI_BINDING_STORE_BENCH_OUTPUT").expect("output required");
    std::fs::write(
        output,
        serde_json::to_vec_pretty(&json!({"records":rows,"durability":"WAL FULL"})).unwrap(),
    )
    .unwrap();
}
