//! Opt-in diagnostics only: absent from normal javascript builds.
//! Nanoseconds are inclusive between marks; not a substitute for a CPU profile.
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
const NAMES: [&str; 16] = [
    "init.runtime",
    "init.context",
    "init.native",
    "init.bootstrap",
    "init.declare",
    "init.evaluate",
    "init.setup",
    "init.finish",
    "call.lookup",
    "call.input",
    "call.context",
    "call.execute",
    "call.await",
    "call.output",
    "call.state",
    "call.finish",
];
struct Bucket {
    count: AtomicU64,
    nanos: AtomicU64,
}
impl Bucket {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            nanos: AtomicU64::new(0),
        }
    }
}
static BUCKETS: [Bucket; 16] = [const { Bucket::new() }; 16];
fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RESTAI_JS_PROFILE").is_some())
}
pub(super) struct Meter(Option<Instant>);
impl Meter {
    pub(super) fn new() -> Self {
        Self(enabled().then(Instant::now))
    }
    pub(super) fn mark(&mut self, stage: usize) {
        if let Some(previous) = self.0.as_mut() {
            let now = Instant::now();
            let ns = now
                .duration_since(*previous)
                .as_nanos()
                .min(u64::MAX as u128) as u64;
            BUCKETS[stage].count.fetch_add(1, Ordering::Relaxed);
            BUCKETS[stage].nanos.fetch_add(ns, Ordering::Relaxed);
            *previous = now;
        }
    }
}
pub(super) fn dump() {
    if enabled() {
        let stages=NAMES.iter().zip(BUCKETS.iter()).map(|(name,b)|{let n=b.count.load(Ordering::Relaxed);let ns=b.nanos.load(Ordering::Relaxed);serde_json::json!({"stage":name,"count":n,"total_ns":ns,"mean_ns":if n==0{0.0}else{ns as f64/n as f64}})}).collect::<Vec<_>>();
        eprintln!(
            "{}",
            serde_json::json!({"diagnostic":"restai_js_phases","stages":stages})
        );
    }
}
