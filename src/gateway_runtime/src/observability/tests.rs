use super::{Metrics, Observation, ReportQueue};
use crate::state::Phase;
use std::sync::Arc;
use std::time::Instant;
#[test]
fn bounded_exporter_drops_without_blocking() {
    let q = ReportQueue::new(1).unwrap();
    use crate::Observer;
    let m = Metrics::default();
    let s = m.series("/x").unwrap();
    let mut o = Observation::new(1, "/x".into(), None, Some(s.clone()), 0, None, false);
    o.finish(Phase::Completed);
    let r = o.report.clone();
    q.on_report(r.clone());
    q.on_report(r);
    assert_eq!(q.dropped(), 1);
    assert!(q.pop().is_some());
    drop(o);
    let text = m.render();
    assert!(text.contains("status_class=\"2xx\"} 1"));
    assert!(text.contains("le=\"+Inf\"} 1"));
    assert!(text.contains("restai_active_requests{route=\"/x\"} 0"));
}
#[test]
fn warmed_request_observation_and_bounded_handoff_are_zero_allocation() {
    let m = Metrics::default();
    let series = m.series("/warm").unwrap();
    let path: Arc<str> = "/warm".into();
    let queue = Arc::new(ReportQueue::new(8).unwrap());
    let run = || {
        let mut o = Observation::new(
            42,
            path.clone(),
            None,
            Some(series.clone()),
            0,
            Some(queue.clone()),
            false,
        );
        o.finish(Phase::Completed);
        drop(o);
        assert!(queue.pop().is_some());
    };
    for _ in 0..100 {
        run();
    }
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            run();
        }
    });
    assert_eq!(info.count_total, 0);
}
#[test]
#[ignore = "manual release observation microbenchmark; not an HTTP SLO"]
fn request_observation_benchmark() {
    let m = Metrics::default();
    let series = m.series("/bench").unwrap();
    let path: Arc<str> = "/bench".into();
    let mut samples = Vec::with_capacity(100000);
    for i in 0..100000 {
        let start = Instant::now();
        let mut o = Observation::new(i, path.clone(), None, Some(series.clone()), 0, None, false);
        o.finish(Phase::Completed);
        drop(o);
        samples.push(start.elapsed().as_nanos());
    }
    samples.sort_unstable();
    println!(
        "observation_ns p50={} p99={} samples={}",
        samples[50000],
        samples[99000],
        samples.len()
    );
}

#[cfg(not(feature = "otel"))]
#[test]
fn otel_configuration_requires_compiled_feature() {
    let mut c = crate::config::Config::default();
    c.observability.enabled = true;
    c.observability.trace_context = true;
    c.observability.otel.enabled = true;
    assert!(
        c.observability
            .validate(&c)
            .unwrap_err()
            .to_string()
            .contains("otel Cargo feature")
    );
}
