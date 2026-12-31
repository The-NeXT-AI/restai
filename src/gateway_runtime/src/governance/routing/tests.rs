use super::*;
use crate::{access::RateConfig, config::Config, plugin::Registry};
use std::{sync::Arc, time::Instant};
fn config() -> Config {
    toml::from_str(
        r#"
[[routes]]
path="/chat"
client_protocol="openai"
upstream_protocol="openai"
upstream_url="http://127.0.0.1:1"
[[routing.deployments]]
id="a"
protocol="openai"
url="http://127.0.0.1:2"
model="upstream"
weight=1
max_inflight=1
failure_threshold=1
cooldown_ms=5
[[routing.deployments]]
id="b"
protocol="openai"
url="http://127.0.0.1:3"
model="upstream"
weight=3
max_inflight=1
[[routing.models]]
path="/chat"
model="alias"
deployments=["a","b"]
"#,
    )
    .unwrap()
}
fn prepare(c: &Config, bank: &StateBank) -> PreparedRouting {
    c.validate(&Registry::builtins()).unwrap();
    let routing = PreparedRouting::prepare(c, &Registry::builtins(), bank)
        .unwrap()
        .0;
    bank.commit(&routing);
    routing
}
#[test]
fn peer_groups_rank_only_eligible_deployments_and_honor_live_load() {
    let mut c: Config = toml::from_str(
        r#"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
routing_only = true
[federation]
node_id = "center"
[[federation.peers]]
id = "edge"
import = true
url = "https://edge.example"
import_model_alias_prefix = "lab/"
dial_token_env = "DIAL"
[[routing.deployments]]
id = "gpu"
provider = "peer:edge"
model = "local"
weight = 6
max_inflight = 1
[[routing.deployments]]
id = "a"
protocol = "openai"
url = "https://a.example"
model = "upstream"
weight = 1
[[routing.deployments]]
id = "b"
protocol = "openai"
url = "https://b.example"
model = "upstream"
weight = 3
[[routing.models]]
path = "/v1/chat/completions"
model = "pool"
deployments = ["gpu", "a", "b"]
strategy = "weighted"
"#,
    )
    .unwrap();
    let r = prepare(&c, &StateBank::default());
    let gpu = r.exact_candidates(0, "pool").next().unwrap();
    for online in [true, false] {
        let mut counts = [0; 3];
        for _ in 0..100 {
            let s = r
                .select_with(0, "pool", Some(8), |i| online || i != gpu)
                .unwrap();
            counts[match s.lease.id().as_ref() {
                "gpu" => 0,
                "a" => 1,
                "b" => 2,
                _ => unreachable!(),
            }] += 1;
        }
        assert_eq!(counts, if online { [60, 10, 30] } else { [0, 25, 75] });
    }
    let saturated = r.select(0, "pool").unwrap();
    assert_eq!(saturated.lease.id().as_ref(), "gpu");
    let chosen_a = (0..100)
        .filter(|_| r.select(0, "pool").unwrap().lease.id().as_ref() == "a")
        .count();
    assert_eq!(chosen_a, 25);
    drop(saturated);
    c.routing.deployments[0].max_inflight = 8;
    c.routing.models[0].strategy = "least_inflight".into();
    let r = prepare(&c, &StateBank::default());
    let busy = r.select(0, "pool").unwrap();
    assert_eq!(busy.lease.id().as_ref(), "gpu");
    for _ in 0..6 {
        assert_ne!(r.select(0, "pool").unwrap().lease.id().as_ref(), "gpu");
    }
}
#[test]
fn weighted_distribution_and_warmed_selection_are_allocation_free() {
    let r = prepare(&config(), &StateBank::default());
    let mut a = 0;
    let mut b = 0;
    for _ in 0..400 {
        let s = r.select(0, "alias").unwrap();
        if s.lease.id().as_ref() == "a" {
            a += 1
        } else {
            b += 1
        }
    }
    assert_eq!((a, b), (100, 300));
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            std::hint::black_box(r.select(0, "alias").unwrap());
        }
    });
    assert_eq!(info.count_total, 0);
    assert!(r.select(0, "unknown").is_err());
}
#[test]
fn saturation_falls_back_before_dispatch_and_never_multiplies_capacity() {
    let r = Arc::new(prepare(&config(), &StateBank::default()));
    let a = r.select(0, "alias").unwrap();
    let b = r.select(0, "alias").unwrap();
    assert_ne!(a.lease.id(), b.lease.id());
    assert!(r.select(0, "alias").is_err());
    std::thread::spawn(move || drop(a)).join().unwrap();
    assert!(r.select(0, "alias").is_ok());
    drop(b);
    assert_eq!(r.status().iter().map(|s| s.inflight).sum::<usize>(), 0);
}
#[test]
fn circuit_and_half_open_survive_reload_and_cancelled_probe_recovers() {
    let mut c = config();
    c.routing.models[0].strategy = "priority".into();
    let bank = StateBank::default();
    let r = prepare(&c, &bank);
    let mut s = r.select(0, "alias").unwrap();
    s.lease.dispatched();
    s.lease.finish(crate::state::Phase::Failed);
    drop(s);
    let next = prepare(&c, &bank);
    assert_eq!(next.select(0, "alias").unwrap().lease.id().as_ref(), "b");
    std::thread::sleep(std::time::Duration::from_millis(7));
    let probe = next.select(0, "alias").unwrap();
    assert_eq!(probe.lease.id().as_ref(), "a");
    assert_eq!(next.select(0, "alias").unwrap().lease.id().as_ref(), "b");
    drop(probe);
    std::thread::sleep(std::time::Duration::from_millis(7));
    let mut probe = next.select(0, "alias").unwrap();
    probe.lease.dispatched();
    probe.lease.finish(crate::state::Phase::Completed);
    drop(probe);
    assert_eq!(next.status()[0].circuit, "closed");
}
#[test]
fn client_errors_do_not_open_circuit_but_429_honors_retry_after() {
    let mut c = config();
    c.routing.models[0].strategy = "priority".into();
    let r = prepare(&c, &StateBank::default());
    let mut s = r.select(0, "alias").unwrap();
    s.lease.dispatched();
    s.lease.rejected(http::StatusCode::BAD_REQUEST, None);
    s.lease.finish(crate::state::Phase::Failed);
    drop(s);
    assert_eq!(r.status()[0].failures, 0);
    let mut s = r.select(0, "alias").unwrap();
    s.lease.dispatched();
    s.lease.rejected(
        http::StatusCode::TOO_MANY_REQUESTS,
        Some(&http::HeaderValue::from_static("60")),
    );
    drop(s);
    assert_eq!(r.status()[0].circuit, "open");
    assert_eq!(r.select(0, "alias").unwrap().lease.id().as_ref(), "b");
}
#[test]
fn byok_429_never_creates_shared_circuit_debt() {
    let mut c = config();
    c.routing.models[0].strategy = "priority".into();
    c.routing.deployments[0].byok = true;
    c.observability.enabled = true;
    c.observability.usage = true;
    c.byok = Some(Arc::new(crate::config::ByokConfig::default()));
    let bank = StateBank::default();
    let r = prepare(&c, &bank);
    let mut s = r.select(0, "alias").unwrap();
    s.lease.dispatched();
    s.lease.rejected(
        http::StatusCode::TOO_MANY_REQUESTS,
        Some(&http::HeaderValue::from_static("60")),
    );
    s.lease.finish(crate::state::Phase::Failed);
    drop(s);
    let next = prepare(&c, &bank);
    assert_eq!(next.status()[0].failures, 0);
    assert_eq!(next.status()[0].circuit, "closed");
    assert_eq!(next.select(0, "alias").unwrap().lease.id().as_ref(), "a");
}
struct Last;
impl DeploymentSelector for Last {
    fn name(&self) -> &str {
        "last"
    }
    fn select(&self, c: &[Candidate<'_>], _: u64) -> usize {
        c.len() - 1
    }
}
#[test]
fn trusted_selector_is_prepared_once_and_returns_bounded_index() {
    let mut c = config();
    c.routing.models[0].strategy = "last".into();
    let mut registry = Registry::builtins();
    registry.register_selector(Arc::new(Last)).unwrap();
    assert!(registry.register_selector(Arc::new(Last)).is_err());
    c.validate(&registry).unwrap();
    let r = PreparedRouting::prepare(&c, &registry, &StateBank::default())
        .unwrap()
        .0;
    assert_eq!(r.select(0, "alias").unwrap().lease.id().as_ref(), "b");
}
#[test]
fn malformed_and_unknown_configuration_fails_before_publication() {
    for mutate in [0, 1, 2, 3] {
        let mut c = config();
        match mutate {
            0 => c.routing.models[0].deployments.push("missing".into()),
            1 => c.routing.models[0].deployments.push("a".into()),
            2 => c.routing.deployments[0].weight = 0,
            _ => c.routing.models[0].strategy = "missing".into(),
        }
        assert!(c.validate(&Registry::builtins()).is_err());
    }
}
#[test]
fn deployment_rate_debt_is_not_reset_when_removed_and_readded() {
    let mut c = config();
    c.routing.deployments[0].rate = Some(RateConfig {
        requests: 1,
        period_ms: 60_000,
        burst_extra: 0,
        worker_slices: 0,
    });
    c.routing.models[0].deployments = vec!["a".into()];
    let bank = StateBank::default();
    let r = prepare(&c, &bank);
    drop(r.select(0, "alias").unwrap());
    drop(r);
    let r = prepare(&c, &bank);
    assert!(r.select(0, "alias").is_err());
    c.routing.deployments[0].rate.as_mut().unwrap().requests = 2;
    assert!(PreparedRouting::prepare(&c, &Registry::builtins(), &bank).is_err());
}
#[test]
fn least_inflight_and_priority_are_bounded() {
    for strategy in ["least_inflight", "priority"] {
        let mut c = config();
        c.routing.models[0].strategy = strategy.into();
        let r = prepare(&c, &StateBank::default());
        let a = r.select(0, "alias").unwrap();
        let b = r.select(0, "alias").unwrap();
        assert_ne!(a.lease.id(), b.lease.id());
        assert!(r.select(0, "alias").is_err());
    }
}
#[test]
#[ignore = "manual release model routing microbenchmark; not an HTTP SLO"]
fn selection_benchmark() {
    let r = prepare(&config(), &StateBank::default());
    let mut samples = Vec::with_capacity(100000);
    for _ in 0..100000 {
        let start = Instant::now();
        drop(std::hint::black_box(r.select(0, "alias").unwrap()));
        samples.push(start.elapsed().as_nanos());
    }
    samples.sort_unstable();
    println!(
        "routing_ns p50={} p99={} samples={}",
        samples[50000],
        samples[99000],
        samples.len()
    );
}
#[test]
fn shared_provider_admission_is_zero_allocation_and_never_resets_rate_debt() {
    let mut c = config();
    c.routing.quotas = vec![QuotaConfig {
        id: "account".into(),
        max_inflight: 1,
        rate: None,
        tokens_per_minute: None,
    }];
    for d in &mut c.routing.deployments {
        d.quota = Some("account".into());
    }
    let bank = StateBank::default();
    let r = prepare(&c, &bank);
    for _ in 0..100 {
        drop(r.select(0, "alias").unwrap());
    }
    let info = allocation_counter::measure(|| {
        for _ in 0..1000 {
            std::hint::black_box(r.select(0, "alias").unwrap());
        }
    });
    assert_eq!(info.count_total, 0);
    let hold = r.select(0, "alias").unwrap();
    assert!(r.select(0, "alias").is_err());
    drop(hold);
    let mut bad = c.clone();
    bad.routing.quotas[0].max_inflight = 2;
    assert!(PreparedRouting::prepare(&bad, &Registry::builtins(), &bank).is_err());
}
#[test]
fn deployment_meter_rejects_regressing_usage_without_refunding_unknown_tokens() {
    let mut c = config();
    c.routing.deployments[0].tokens = Some(DeploymentTokenLimit {
        tokens_per_minute: 16,
        max_input_tokens: 8,
        max_output_tokens: 8,
    });
    c.routing.models[0].deployments = vec!["a".into()];
    let r = prepare(&c, &StateBank::default());
    let mut s = r.select(0, "alias").unwrap();
    s.lease.dispatched();
    let mut usage = crate::billing::BillingRecord {
        input_tokens: Some(5),
        output_tokens: Some(3),
        ..Default::default()
    };
    s.lease.observe(&usage, false).unwrap();
    usage.input_tokens = Some(4);
    usage.output_tokens = Some(2);
    assert!(s.lease.observe(&usage, true).is_err());
    drop(s);
    assert!(r.select(0, "alias").is_err());
}

#[test]
fn shared_rpm_is_not_consumed_by_candidates_rejected_by_local_limits() {
    for token_limited in [false, true] {
        let mut c = config();
        c.routing.models[0].strategy = "priority".into();
        c.routing.quotas = vec![QuotaConfig {
            id: "account".into(),
            max_inflight: 8,
            rate: Some(RateConfig {
                requests: 2,
                period_ms: 60_000,
                burst_extra: 1,
                worker_slices: 0,
            }),
            tokens_per_minute: None,
        }];
        for d in &mut c.routing.deployments {
            d.quota = Some("account".into());
        }
        if token_limited {
            c.routing.deployments[0].tokens = Some(DeploymentTokenLimit {
                tokens_per_minute: 16,
                max_input_tokens: 8,
                max_output_tokens: 8,
            });
        } else {
            c.routing.deployments[0].rate = Some(RateConfig {
                requests: 1,
                period_ms: 60_000,
                burst_extra: 0,
                worker_slices: 0,
            });
        }
        let r = prepare(&c, &StateBank::default());
        let mut first = r.select(0, "alias").unwrap();
        assert_eq!(first.lease.id().as_ref(), "a");
        first.lease.dispatched();
        first.lease.finish(crate::state::Phase::Completed);
        drop(first);
        let second = r
            .select(0, "alias")
            .expect("backup must retain the second shared RPM slot");
        assert_eq!(second.lease.id().as_ref(), "b");
        drop(second);
        assert!(
            r.select(0, "alias").is_err(),
            "the shared RPM ceiling still applies"
        );
    }
}

#[test]
fn abandoned_preparations_do_not_pin_new_deployment_or_quota_policies() {
    let mut c = config();
    c.routing.quotas = vec![QuotaConfig {
        id: "new-account".into(),
        max_inflight: 1,
        rate: None,
        tokens_per_minute: None,
    }];
    c.routing.deployments[0].quota = Some("new-account".into());
    c.routing.models[0].deployments = vec!["a".into()];
    let bank = StateBank::default();
    let candidate = PreparedRouting::prepare(&c, &Registry::builtins(), &bank).unwrap();
    drop(candidate);
    c.routing.quotas[0].max_inflight = 2;
    c.routing.deployments[0].rate = Some(RateConfig {
        requests: 2,
        period_ms: 60_000,
        burst_extra: 0,
        worker_slices: 0,
    });
    assert!(PreparedRouting::prepare(&c, &Registry::builtins(), &bank).is_ok());
}

fn tiered_config() -> Config {
    let mut c = config();
    for id in ["c", "d"] {
        let mut d = c.routing.deployments[0].clone();
        d.id = id.into();
        c.routing.deployments.push(d);
        c.routing.models[0].deployments.push(id.into());
    }
    c.routing.deployments[0].weight = 6;
    c.routing.models[0].strategy = "tiered".into();
    c.routing.policies.push(RoutingPolicyConfig {
        name: "tiered".into(),
        selector: "restai.tiered_v1".into(),
        binding: None,
        migrate_on: vec![],
        options: serde_json::json!({"tiers":[
            {"members":["a","b","c"],"balance":"weighted"},
            {"members":["d"],"balance":"least_inflight"}
        ]}),
    });
    c
}

async fn tier_pick(r: &PreparedRouting) -> crate::Result<execution::Selection> {
    r.resolve(0, "alias", None, None, None, |_| true, |_| Ok(Some(())))
        .await
        .map(|(s, _)| s)
}

#[tokio::test]
async fn tiered_selection_preserves_capacity_distribution_and_zero_warm_allocations() {
    use std::future::Future;
    let c = tiered_config();
    let r = prepare(&c, &StateBank::default());
    let mut counts = [0u32; 4];
    for _ in 0..100_000 {
        let selected = tier_pick(&r).await.unwrap();
        counts[selected.route - 1] += 1;
    }
    assert_eq!(counts[3], 0);
    for (n, target) in counts.into_iter().zip([60_000, 30_000, 10_000]) {
        assert!(n.abs_diff(target) < 1000, "{counts:?}");
    }
    let held = r
        .resolve(0, "alias", None, None, None, |i| i == 1, |_| Ok(Some(())))
        .await
        .unwrap();
    let mut b = 0;
    for _ in 0..100_000 {
        let selected = tier_pick(&r).await.unwrap();
        assert!(matches!(selected.route, 2 | 3));
        b += usize::from(selected.route == 2);
    }
    assert!(b.abs_diff(75_000) < 1000, "{b}");
    let _second = tier_pick(&r).await.unwrap();
    let _third = tier_pick(&r).await.unwrap();
    let fourth = tier_pick(&r).await.unwrap();
    assert_eq!(fourth.lease.id().as_ref(), "d");
    assert!(matches!(
        tier_pick(&r).await,
        Err(crate::Error::Policy {
            status: http::StatusCode::SERVICE_UNAVAILABLE,
            ..
        })
    ));
    drop(held);
    let n = allocation_counter::measure(|| {
        let mut fut = std::pin::pin!(tier_pick(&r));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            fut.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Ok(_))
        ));
    });
    assert_eq!(n.count_total, 0);
}

#[tokio::test]
async fn tiered_soft_affinity_respects_current_capacity_and_permissions() {
    let mut c = tiered_config();
    c.routing.policies[0].options["affinity_ttl_secs"] = serde_json::json!(30);
    let r = prepare(&c, &StateBank::default());
    let pick = |denied| {
        r.resolve_request(
            RoutingRequest {
                session: Some("trusted"),
                model: "alias",
                identity: Some((1, 2)),
                ..Default::default()
            },
            move |i| i != denied,
            |_| Ok(Some(())),
        )
    };
    let (mut s, _) = pick(0).await.unwrap();
    let route = s.route;
    let run = s.schedule.as_mut().unwrap();
    run.dispatched();
    run.finish(crate::state::Phase::Completed, true);
    assert_ne!(pick(0).await.unwrap().0.route, route);
    drop(s);
    for _ in 0..32 {
        assert_eq!(pick(0).await.unwrap().0.route, route)
    }
    assert_ne!(pick(route).await.unwrap().0.route, route);
}

#[tokio::test]
async fn tiered_cooldown_uses_earliest_authorized_deadline() {
    let r = prepare(&tiered_config(), &StateBank::default());
    for i in 1..=4 {
        let (mut s, _) = r
            .resolve(
                0,
                "alias",
                None,
                None,
                None,
                |idx| idx == i,
                |_| Ok(Some(())),
            )
            .await
            .unwrap();
        s.lease.dispatched();
        s.lease.rejected(
            http::StatusCode::TOO_MANY_REQUESTS,
            Some(&(i as u64 * 10).into()),
        );
        s.lease.mark_temporary();
    }
    let err = r
        .resolve(0, "alias", None, None, None, |i| i >= 2, |_| Ok(Some(())))
        .await;
    assert!(matches!(
        err,
        Err(crate::Error::Policy {
            status: http::StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some(20),
            ..
        })
    ));
}

#[test]
fn tiered_retry_requires_explicit_independent_domains_and_same_encoding() {
    let mut c = tiered_config();
    let r = Registry::builtins();
    c.routing.policies[0].options["on_temporary_429"] = serde_json::json!("next_deployment");
    assert!(c.validate(&r).is_err());
    for id in ["one", "two"] {
        c.routing.quotas.push(QuotaConfig {
            id: id.into(),
            max_inflight: 2,
            rate: None,
            tokens_per_minute: None,
        });
    }
    for d in &mut c.routing.deployments {
        d.quota = Some("one".into());
        d.metering_model = Some("m".into());
    }
    assert!(c.validate(&r).is_err());
    c.routing.deployments[3].quota = Some("two".into());
    c.validate(&r).unwrap();
    struct Signed;
    impl crate::plugin::HttpPolicy for Signed {}
    let mut signed = r.clone();
    signed
        .register_http_policy("/chat", Arc::new(Signed))
        .unwrap();
    assert!(c.validate(&signed).is_err());
    c.routing.deployments[3].model = Some("different".into());
    assert!(c.validate(&r).is_err());
}
